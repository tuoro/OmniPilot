//! PR B：下载器实时种子联动、PT 级安全删除、孤儿巡检/清理与 MCP 工具集成测试。

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header::{CONTENT_TYPE, SET_COOKIE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use common::{Auth, HttpResponse, Session, TestApp, spawn_router};
use omni_server::build_emby_app;
use omni_storage::{LibraryItemFilter, LibraryItemType, NewLibraryItem};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

static SCAN_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

const ADMIN_PASSWORD: &str = "AdminPass123!";
const USER_PASSWORD: &str = "alice-pass-123";
const DOWNLOADER_PASSWORD: &str = "super-secret-downloader-pass";

#[derive(Clone)]
struct MockFile {
    name: String,
    size: u64,
    completed: u64,
}

#[derive(Clone)]
struct MockTorrent {
    id: i64,
    hash: String,
    name: String,
    state: String,
    progress: f64,
    total_size: u64,
    ratio: f64,
    seeding_time: i64,
    save_path: String,
    files: Vec<MockFile>,
    error: i64,
}

impl MockTorrent {
    fn movie(hash: &str, name: &str, save_path: &str) -> Self {
        Self {
            id: 1,
            hash: hash.to_owned(),
            name: name.to_owned(),
            state: "uploading".to_owned(),
            progress: 1.0,
            total_size: 1024,
            ratio: 2.0,
            seeding_time: 80 * 3600,
            save_path: save_path.to_owned(),
            files: vec![MockFile {
                name: name.to_owned(),
                size: 1024,
                completed: 1024,
            }],
            error: 0,
        }
    }

    fn qb_json(&self) -> Value {
        json!({
            "hash": self.hash,
            "name": self.name,
            "state": self.state,
            "progress": self.progress,
            "total_size": self.total_size,
            "size": self.total_size,
            "ratio": self.ratio,
            "seeding_time": self.seeding_time,
            "save_path": self.save_path,
        })
    }

    fn tr_json(&self) -> Value {
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|file| {
                json!({
                    "name": file.name,
                    "length": file.size,
                    "bytesCompleted": file.completed,
                })
            })
            .collect();
        let file_stats: Vec<Value> = self
            .files
            .iter()
            .map(|file| json!({"bytesCompleted": file.completed, "wanted": true, "priority": 0}))
            .collect();
        json!({
            "id": self.id,
            "hashString": self.hash,
            "name": self.name,
            "status": tr_status(&self.state),
            "percentDone": self.progress,
            "totalSize": self.total_size,
            "uploadRatio": self.ratio,
            "secondsSeeding": self.seeding_time,
            "downloadDir": self.save_path,
            "files": files,
            "fileStats": file_stats,
            "error": self.error,
        })
    }
}

fn tr_status(state: &str) -> i64 {
    match state {
        "downloading" => 4,
        "seeding" | "uploading" => 6,
        "paused" => 0,
        "checking" => 2,
        _ => 0,
    }
}

#[derive(Clone)]
struct MockState {
    online: Arc<AtomicBool>,
    fail_delete: Arc<AtomicBool>,
    torrents: Arc<Mutex<Vec<MockTorrent>>>,
    deletes: Arc<Mutex<Vec<(String, bool)>>>,
}

impl MockState {
    fn new() -> Self {
        Self {
            online: Arc::new(AtomicBool::new(true)),
            fail_delete: Arc::new(AtomicBool::new(false)),
            torrents: Arc::new(Mutex::new(Vec::new())),
            deletes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_online(&self, online: bool) {
        self.online.store(online, Ordering::SeqCst);
    }

    fn push(&self, torrent: MockTorrent) {
        self.torrents.lock().expect("torrents").push(torrent);
    }

    fn has_hash(&self, hash: &str) -> bool {
        self.torrents
            .lock()
            .expect("torrents")
            .iter()
            .any(|torrent| torrent.hash == hash)
    }

    fn delete_count(&self) -> usize {
        self.deletes.lock().expect("deletes").len()
    }
}

async fn spawn_qb(state: MockState) -> String {
    async fn login() -> impl IntoResponse {
        (
            StatusCode::OK,
            [(SET_COOKIE, "SID=test-session; Path=/; HttpOnly")],
            "Ok.",
        )
    }
    async fn info(
        State(state): State<MockState>,
        Query(query): Query<HashMap<String, String>>,
    ) -> impl IntoResponse {
        if !state.online.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "offline").into_response();
        }
        let torrents = state.torrents.lock().expect("torrents");
        let filtered: Vec<Value> = torrents
            .iter()
            .filter(|torrent| {
                query
                    .get("hashes")
                    .is_none_or(|hash| hash.eq_ignore_ascii_case(&torrent.hash))
            })
            .map(MockTorrent::qb_json)
            .collect();
        Json(Value::Array(filtered)).into_response()
    }
    async fn files(
        State(state): State<MockState>,
        Query(query): Query<HashMap<String, String>>,
    ) -> impl IntoResponse {
        if !state.online.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "offline").into_response();
        }
        let hash = query.get("hash").cloned().unwrap_or_default();
        let torrents = state.torrents.lock().expect("torrents");
        let Some(torrent) = torrents.iter().find(|torrent| torrent.hash == hash) else {
            return (StatusCode::OK, Json(json!([]))).into_response();
        };
        let files: Vec<Value> = torrent
            .files
            .iter()
            .map(|file| {
                json!({
                    "name": file.name,
                    "size": file.size,
                    "progress": if file.size == 0 { 1.0 } else { file.completed as f64 / file.size as f64 },
                    "bytesCompleted": file.completed,
                })
            })
            .collect();
        Json(Value::Array(files)).into_response()
    }
    async fn delete(
        State(state): State<MockState>,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> impl IntoResponse {
        if !state.online.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "offline").into_response();
        }
        if state.fail_delete.load(Ordering::SeqCst) {
            return (StatusCode::OK, "Fails.").into_response();
        }
        let delete_files = form.get("deleteFiles").is_some_and(|value| value == "true");
        let hashes: Vec<String> = form
            .get("hashes")
            .map(|value| value.split('|').map(str::to_owned).collect())
            .unwrap_or_default();
        {
            let mut torrents = state.torrents.lock().expect("torrents");
            if delete_files {
                for torrent in torrents.iter().filter(|torrent| {
                    hashes
                        .iter()
                        .any(|hash| hash.eq_ignore_ascii_case(&torrent.hash))
                }) {
                    for file in &torrent.files {
                        let _ =
                            std::fs::remove_file(Path::new(&torrent.save_path).join(&file.name));
                    }
                }
            }
            for hash in &hashes {
                torrents.retain(|torrent| !torrent.hash.eq_ignore_ascii_case(hash));
            }
        }
        {
            let mut deletes = state.deletes.lock().expect("deletes");
            for hash in hashes {
                deletes.push((hash, delete_files));
            }
        }
        (StatusCode::OK, "Ok.").into_response()
    }
    let router = Router::new()
        .route("/api/v2/auth/login", post(login))
        .route("/api/v2/torrents/info", get(info))
        .route("/api/v2/torrents/files", get(files))
        .route("/api/v2/torrents/delete", post(delete))
        .with_state(state);
    format!("http://{}", spawn_router(router).await)
}

async fn spawn_tr(state: MockState) -> String {
    async fn rpc(State(state): State<MockState>, Json(body): Json<Value>) -> impl IntoResponse {
        if !state.online.load(Ordering::SeqCst) {
            return (StatusCode::SERVICE_UNAVAILABLE, "offline").into_response();
        }
        let method = body
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let args = body.get("arguments").cloned().unwrap_or_else(|| json!({}));
        match method {
            "torrent-get" => {
                let ids: Vec<String> = args
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .map(|id| match id {
                                Value::String(text) => text.to_ascii_lowercase(),
                                Value::Number(number) => number.to_string(),
                                _ => String::new(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let torrents = state.torrents.lock().expect("torrents");
                let filtered: Vec<Value> = torrents
                    .iter()
                    .filter(|torrent| {
                        ids.is_empty()
                            || ids.iter().any(|id| {
                                id.eq_ignore_ascii_case(&torrent.hash)
                                    || id == &torrent.id.to_string()
                            })
                    })
                    .map(MockTorrent::tr_json)
                    .collect();
                (
                    StatusCode::OK,
                    Json(json!({"result": "success", "arguments": {"torrents": filtered}})),
                )
                    .into_response()
            }
            "torrent-remove" => {
                if state.fail_delete.load(Ordering::SeqCst) {
                    return (
                        StatusCode::OK,
                        Json(json!({"result": "delete rejected", "arguments": {}})),
                    )
                        .into_response();
                }
                let delete_files = args
                    .get("delete-local-data")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ids: Vec<String> = args
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .map(|id| match id {
                                Value::String(text) => text.to_ascii_lowercase(),
                                Value::Number(number) => number.to_string(),
                                _ => String::new(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                {
                    let mut torrents = state.torrents.lock().expect("torrents");
                    let mut removed = Vec::new();
                    torrents.retain(|torrent| {
                        let matches = ids.iter().any(|id| {
                            id.eq_ignore_ascii_case(&torrent.hash) || id == &torrent.id.to_string()
                        });
                        if matches {
                            removed.push(torrent.hash.clone());
                        }
                        !matches
                    });
                    let mut deletes = state.deletes.lock().expect("deletes");
                    for hash in removed {
                        deletes.push((hash, delete_files));
                    }
                }
                (
                    StatusCode::OK,
                    Json(json!({"result": "success", "arguments": {}})),
                )
                    .into_response()
            }
            _ => (
                StatusCode::OK,
                Json(json!({"result": "success", "arguments": {}})),
            )
                .into_response(),
        }
    }
    let router = Router::new()
        .route("/transmission/rpc", post(rpc))
        .with_state(state);
    format!("http://{}", spawn_router(router).await)
}

async fn create_downloader(
    app: &TestApp,
    token: &str,
    name: &str,
    kind: &str,
    base_url: &str,
) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(token),
            Some(&json!({
                "name": name,
                "kind": kind,
                "base_url": base_url,
                "username": "admin",
                "password": DOWNLOADER_PASSWORD,
                "is_default": false,
                "is_active": true,
                "timeout_secs": 2,
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("downloader id")
}

async fn create_root(app: &TestApp, token: &str, name: &str, kind: &str, path: &Path) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(token),
            Some(&json!({
                "name": name,
                "kind": kind,
                "path": path.to_string_lossy(),
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("root id")
}

async fn scan(app: &TestApp, token: &str, root_id: i64) -> HttpResponse {
    app.request(
        Method::POST,
        &format!("/api/v1/library/roots/{root_id}/scan"),
        Auth::Bearer(token),
        None,
    )
    .await
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, bytes).expect("write fixture file");
}

async fn items_in_root(app: &TestApp, root_id: i64) -> Vec<omni_storage::LibraryItem> {
    app.state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            limit: None,
            include_missing: true,
            ..LibraryItemFilter::default()
        })
        .await
        .expect("list items")
}

async fn visible_items_in_root(app: &TestApp, root_id: i64) -> Vec<omni_storage::LibraryItem> {
    app.state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            limit: None,
            ..LibraryItemFilter::default()
        })
        .await
        .expect("visible items")
}

async fn create_normal_user(app: &TestApp, admin_token: &str, name: &str) -> Session {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(admin_token),
            Some(&json!({"name": name, "password": USER_PASSWORD})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    app.login(name, USER_PASSWORD).await
}

fn hash(byte: u8) -> String {
    format!("{:02x}", byte).repeat(20)
}

async fn mcp_request(app: &TestApp, auth: Auth<'_>, body: Value) -> HttpResponse {
    app.request(Method::POST, "/api/v1/mcp", auth, Some(&body))
        .await
}

async fn emby_request(
    router: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> HttpResponse {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header("x-emby-token", token);
    }
    let payload = body
        .map(|value| serde_json::to_vec(value).expect("body serializes"))
        .unwrap_or_default();
    let request = builder
        .body(Body::from(payload))
        .expect("emby request builds");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("emby responds");
    let status = response.status();
    let headers: HeaderMap = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .expect("emby body collects")
        .to_vec();
    HttpResponse {
        status,
        headers,
        bytes,
    }
}

async fn create_mcp_key(app: &TestApp, admin_token: &str, scopes: &[&str]) -> String {
    let response = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(admin_token),
            Some(&json!({"name": "library-safety", "scopes": scopes})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["raw_key"]
        .as_str()
        .expect("raw key")
        .to_owned()
}

#[tokio::test]
async fn qb_scan_skips_incomplete_binds_completed_and_fail_open_preserves_binding() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-qb-scan").await;
    let (admin, _api_key) = app.bootstrap_admin("ptqbs").await;
    let dir = common::TempDir::new("qb-scan-root");
    let root_path = dir.path.join("movies");
    std::fs::create_dir_all(&root_path).expect("root dir");
    let done = root_path.join("Done (2020).mkv");
    let partial = root_path.join("Partial (2021).mkv");
    write_file(&done, b"done movie");
    write_file(&partial, b"partial movie");

    let mock = MockState::new();
    let mut done_torrent =
        MockTorrent::movie(&hash(0x11), "Done (2020).mkv", &root_path.to_string_lossy());
    done_torrent.id = 1;
    mock.push(done_torrent);
    let mut partial_torrent = MockTorrent::movie(
        &hash(0x12),
        "Partial (2021).mkv",
        &root_path.to_string_lossy(),
    );
    partial_torrent.id = 2;
    partial_torrent.state = "downloading".to_owned();
    partial_torrent.progress = 0.4;
    partial_torrent.ratio = 0.0;
    partial_torrent.seeding_time = 0;
    partial_torrent.files[0].completed = 400;
    mock.push(partial_torrent);
    let base_url = spawn_qb(mock.clone()).await;
    let downloader_id = create_downloader(
        &app,
        &admin.access_token,
        "qb-scan",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(&app, &admin.access_token, "QB Movies", "movies", &root_path).await;

    let response = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let items = items_in_root(&app, root_id).await;
    assert_eq!(items.len(), 1, "incomplete file must be skipped");
    assert!(items[0].path.ends_with("Done (2020).mkv"));
    assert_eq!(items[0].downloader_id, Some(downloader_id));
    assert_eq!(items[0].torrent_hash.as_deref(), Some(hash(0x11).as_str()));

    // 下载器离线：扫描 Fail-Open，不清空既有绑定。
    mock.set_online(false);
    let offline_scan = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(
        offline_scan.status,
        StatusCode::OK,
        "{}",
        offline_scan.text()
    );
    let after_offline = items_in_root(&app, root_id).await;
    let bound_done = after_offline
        .iter()
        .find(|item| item.path.ends_with("Done (2020).mkv"))
        .expect("completed item still present");
    assert_eq!(bound_done.downloader_id, Some(downloader_id));
    assert_eq!(
        bound_done.torrent_hash.as_deref(),
        Some(hash(0x11).as_str())
    );
}

#[tokio::test]
async fn transmission_scan_skips_incomplete_and_binds_completed() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-tr-scan").await;
    let (admin, _api_key) = app.bootstrap_admin("pttrs").await;
    let dir = common::TempDir::new("tr-scan-root");
    let root_path = dir.path.join("movies");
    std::fs::create_dir_all(&root_path).expect("root dir");
    write_file(&root_path.join("TR Done (2020).mkv"), b"done");
    write_file(&root_path.join("TR Partial (2021).mkv"), b"partial");

    let mock = MockState::new();
    mock.push(MockTorrent::movie(
        &hash(0x21),
        "TR Done (2020).mkv",
        &root_path.to_string_lossy(),
    ));
    let mut partial = MockTorrent::movie(
        &hash(0x22),
        "TR Partial (2021).mkv",
        &root_path.to_string_lossy(),
    );
    partial.id = 2;
    partial.state = "downloading".to_owned();
    partial.progress = 0.5;
    partial.files[0].completed = 512;
    mock.push(partial);
    let base_url = spawn_tr(mock.clone()).await;
    let downloader_id = create_downloader(
        &app,
        &admin.access_token,
        "tr-scan",
        "transmission",
        &base_url,
    )
    .await;
    let root_id = create_root(&app, &admin.access_token, "TR Movies", "movies", &root_path).await;
    let response = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let items = items_in_root(&app, root_id).await;
    assert_eq!(items.len(), 1);
    assert!(items[0].path.ends_with("TR Done (2020).mkv"));
    assert_eq!(items[0].downloader_id, Some(downloader_id));
    assert_eq!(items[0].torrent_hash.as_deref(), Some(hash(0x21).as_str()));
}

#[tokio::test]
async fn missing_since_soft_lifecycle_hides_from_emby_and_restores_on_reappearance() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-missing").await;
    let (admin, _api_key) = app.bootstrap_admin("ptmiss").await;
    let dir = common::TempDir::new("missing-root");
    let root_path = dir.path.join("movies");
    let file = root_path.join("Ghost (2020).mkv");
    let keep = root_path.join("Keep (2020).mkv");
    write_file(&file, b"ghost movie");
    write_file(&keep, b"keep movie");
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Missing Movies",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Ghost (2020).mkv"))
        .expect("ghost item");
    std::fs::remove_file(&file).expect("remove source");

    let scan_response = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(
        scan_response.status,
        StatusCode::OK,
        "{}",
        scan_response.text()
    );
    let visible = visible_items_in_root(&app, root_id).await;
    assert_eq!(visible.len(), 1, "default list must hide missing item");
    assert!(visible[0].path.ends_with("Keep (2020).mkv"));
    let missing = app
        .state
        .library
        .list_missing_items()
        .await
        .expect("missing items");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].id, item.id);
    assert!(missing[0].missing_since.is_some());

    // Emby 正常查询默认隐藏失联幽灵，条目详情同样返回 404。
    let emby_router = build_emby_app(&app.state);
    let login = emby_request(
        &emby_router,
        Method::POST,
        "/Users/AuthenticateByName",
        None,
        Some(&json!({"Username": "admin", "Pw": ADMIN_PASSWORD})),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let emby_token = login.json()["AccessToken"]
        .as_str()
        .expect("emby token")
        .to_owned();
    let uid = admin.user["id"].as_i64().expect("admin id");
    let emby_list = emby_request(
        &emby_router,
        Method::GET,
        &format!(
            "/emby/Users/{uid}/Items?ParentId={root_id}&Recursive=true&IncludeItemTypes=Movie"
        ),
        Some(&emby_token),
        None,
    )
    .await;
    assert_eq!(emby_list.status, StatusCode::OK, "{}", emby_list.text());
    let emby_list_text = emby_list.text();
    assert!(!emby_list_text.contains("Ghost"));
    assert!(emby_list_text.contains("Keep"));
    let emby_detail = emby_request(
        &emby_router,
        Method::GET,
        &format!("/emby/Users/{uid}/Items/{}", item.id),
        Some(&emby_token),
        None,
    )
    .await;
    assert_eq!(emby_detail.status, StatusCode::NOT_FOUND);

    // 文件恢复：健康扫描自动清空 missing_since。
    write_file(&file, b"ghost movie restored");
    let restored_scan = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(
        restored_scan.status,
        StatusCode::OK,
        "{}",
        restored_scan.text()
    );
    let restored = items_in_root(&app, root_id).await;
    assert_eq!(restored.len(), 2);
    let restored_ghost = restored
        .iter()
        .find(|item| item.path.ends_with("Ghost (2020).mkv"))
        .expect("restored ghost item");
    assert!(
        restored_ghost.missing_since.is_none(),
        "reappearance must clear missing_since"
    );
    assert!(
        app.state
            .library
            .list_missing_items()
            .await
            .expect("missing items")
            .is_empty()
    );
    // 显式删除根目录时，即使条目处于 missing 状态也必须清理其托管目录。
    std::fs::remove_file(&file).expect("remove source again");
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let artwork_dir = app
        .state
        .managed_media_dir
        .join("artwork")
        .join(item.id.to_string());
    write_file(&artwork_dir.join("poster.jpg"), b"poster");
    let deleted_root = app
        .request(
            Method::DELETE,
            &format!("/api/v1/library/roots/{root_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        deleted_root.status,
        StatusCode::NO_CONTENT,
        "{}",
        deleted_root.text()
    );
    assert!(
        !artwork_dir.exists(),
        "delete_root must clean missing item managed dirs"
    );
}

#[tokio::test]
async fn scan_docker_suffix_mapping_ambiguity_and_online_stale_binding_clear() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-docker-suffix").await;
    let (admin, _api_key) = app.bootstrap_admin("ptdock").await;
    let dir = common::TempDir::new("docker-root");
    let root_path = dir.path.join("movies");
    write_file(&root_path.join("Unique (2020).mkv"), b"unique");
    write_file(&root_path.join("A/Dup.mkv"), b"dup a");
    write_file(&root_path.join("B/Dup.mkv"), b"dup b");
    write_file(&root_path.join("C/Dup2.mkv"), b"dup2 c");
    write_file(&root_path.join("D/Dup2.mkv"), b"dup2 d");
    write_file(&root_path.join("Mapped Partial (2021).mkv"), b"partial");

    let mock = MockState::new();
    let unique_hash = hash(0x61);
    let unique = MockTorrent::movie(&unique_hash, "Unique (2020).mkv", "/downloads");
    mock.push(unique);
    let dup_hash = hash(0x62);
    let dup = MockTorrent::movie(&dup_hash, "Dup.mkv", "/downloads");
    mock.push(dup);
    let partial_hash = hash(0x63);
    let mut partial = MockTorrent::movie(&partial_hash, "Mapped Partial (2021).mkv", "/downloads");
    partial.id = 3;
    partial.state = "downloading".to_owned();
    partial.progress = 0.2;
    partial.files[0].completed = 20;
    mock.push(partial);
    let ambiguous_hash = hash(0x64);
    let mut ambiguous = MockTorrent::movie(&ambiguous_hash, "Dup2.mkv", "/downloads");
    ambiguous.id = 4;
    ambiguous.state = "downloading".to_owned();
    ambiguous.progress = 0.1;
    ambiguous.files[0].completed = 10;
    mock.push(ambiguous);
    let base_url = spawn_qb(mock.clone()).await;
    let downloader_id = create_downloader(
        &app,
        &admin.access_token,
        "qb-docker",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Docker Movies",
        "movies",
        &root_path,
    )
    .await;
    let response = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let items = items_in_root(&app, root_id).await;
    assert!(
        !items
            .iter()
            .any(|item| item.path.ends_with("Mapped Partial (2021).mkv")),
        "unique suffix matched incomplete file must be skipped"
    );
    assert!(
        !items.iter().any(|item| item.path.ends_with("Dup2.mkv")),
        "ambiguous suffix incomplete files must all be skipped"
    );
    let unique_item = items
        .iter()
        .find(|item| item.path.ends_with("Unique (2020).mkv"))
        .expect("unique item");
    assert_eq!(unique_item.downloader_id, Some(downloader_id));
    assert_eq!(
        unique_item.torrent_hash.as_deref(),
        Some(unique_hash.as_str())
    );
    let dup_items: Vec<_> = items
        .iter()
        .filter(|item| item.path.ends_with("Dup.mkv"))
        .collect();
    assert_eq!(dup_items.len(), 2);
    assert!(
        dup_items
            .iter()
            .all(|item| item.downloader_id.is_none() && item.torrent_hash.is_none()),
        "ambiguous suffix must not bind either candidate"
    );

    // 下载器在线且确认种子已不存在：清理陈旧绑定。
    mock.torrents
        .lock()
        .expect("torrents")
        .retain(|torrent| torrent.hash != unique_hash);
    let response = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let refreshed = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Unique (2020).mkv"))
        .expect("unique item after refresh");
    assert!(refreshed.downloader_id.is_none());
    assert!(refreshed.torrent_hash.is_none());
}

#[tokio::test]
async fn delete_unbound_offline_force_and_auto_discovery_hr_and_delete_failure() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-unbound-delete").await;
    let (admin, _api_key) = app.bootstrap_admin("ptunbound").await;
    let dir = common::TempDir::new("unbound-root");
    let root_path = dir.path.join("movies");
    let first_file = root_path.join("Auto Local (2020).mkv");
    write_file(&first_file, b"auto local");
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Unbound Movies",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let first_item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Auto Local (2020).mkv"))
        .expect("first item");
    assert!(first_item.downloader_id.is_none());

    let mock = MockState::new();
    mock.set_online(false);
    let base_url = spawn_qb(mock.clone()).await;
    create_downloader(
        &app,
        &admin.access_token,
        "qb-unbound",
        "qbittorrent",
        &base_url,
    )
    .await;

    // 未绑定条目 + 已启用下载器离线且无 force：Fail-Closed 503。
    let blocked = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", first_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(
        blocked.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        blocked.text()
    );
    let blocked_json = blocked.json();
    assert_eq!(blocked_json["blocked_reason"], "downloader_unreachable");
    assert_eq!(blocked_json["requires_force"], true);
    assert!(first_file.exists());
    assert!(
        items_in_root(&app, root_id)
            .await
            .iter()
            .any(|item| item.id == first_item.id)
    );

    // force=true 才允许离线时按本地单文件删除。
    let forced = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", first_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false, "force": true})),
        )
        .await;
    assert_eq!(forced.status, StatusCode::OK, "{}", forced.text());
    assert_eq!(forced.json()["executed"], true);
    assert_eq!(forced.json()["deleted_local_files"], 1);
    assert!(!first_file.exists());

    // 未绑定条目被在线种子实际拥有：自动按绑定种子走完整 H&R 护栏。
    let second_file = root_path.join("Auto Discovered (2021).mkv");
    write_file(&second_file, b"auto discovered");
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let second_item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Auto Discovered (2021).mkv"))
        .expect("second item");
    assert!(second_item.downloader_id.is_none());
    mock.set_online(true);
    let discovered_hash = hash(0x71);
    let mut discovered = MockTorrent::movie(
        &discovered_hash,
        "Auto Discovered (2021).mkv",
        &root_path.to_string_lossy(),
    );
    discovered.id = 10;
    discovered.ratio = 0.1;
    discovered.seeding_time = 3600;
    mock.push(discovered);
    mock.fail_delete.store(true, Ordering::SeqCst);
    let delete_failed = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", second_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false, "force": true})),
        )
        .await;
    assert_eq!(
        delete_failed.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        delete_failed.text()
    );
    assert_eq!(
        delete_failed.json()["blocked_reason"],
        "downloader_delete_failed"
    );
    assert!(second_file.exists());
    assert!(mock.has_hash(&discovered_hash));
    assert!(
        items_in_root(&app, root_id)
            .await
            .iter()
            .any(|item| item.id == second_item.id)
    );

    mock.fail_delete.store(false, Ordering::SeqCst);
    let forced_torrent = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", second_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false, "force": true})),
        )
        .await;
    assert_eq!(
        forced_torrent.status,
        StatusCode::OK,
        "{}",
        forced_torrent.text()
    );
    let forced_json = forced_torrent.json();
    assert_eq!(forced_json["executed"], true);
    assert_eq!(forced_json["deleted_torrent"], true);
    assert_eq!(forced_json["torrent_info"]["torrent_hash"], discovered_hash);
    assert!(!mock.has_hash(&discovered_hash));
    assert!(!second_file.exists());
    assert!(
        !items_in_root(&app, root_id)
            .await
            .iter()
            .any(|item| item.id == second_item.id)
    );
}

#[tokio::test]
async fn multi_file_raw_count_guard_covers_dropped_invalid_path() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-raw-count-guard").await;
    let (admin, _api_key) = app.bootstrap_admin("ptraw").await;
    let dir = common::TempDir::new("raw-count-root");
    let root_path = dir.path.join("movies");
    let file = root_path.join("Pack (2020).mkv");
    write_file(&file, b"pack movie");
    let mock = MockState::new();
    let pack_hash = hash(0x91);
    let mut pack = MockTorrent::movie(&pack_hash, "Pack (2020)", &root_path.to_string_lossy());
    pack.files = vec![
        MockFile {
            name: "Pack (2020).mkv".to_owned(),
            size: 100,
            completed: 100,
        },
        MockFile {
            name: "../evil.mkv".to_owned(),
            size: 100,
            completed: 100,
        },
    ];
    mock.push(pack);
    let base_url = spawn_qb(mock.clone()).await;
    create_downloader(
        &app,
        &admin.access_token,
        "qb-raw",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(&app, &admin.access_token, "Raw Guard", "movies", &root_path).await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let item = items_in_root(&app, root_id).await.remove(0);
    assert_eq!(item.downloader_id, Some(1));
    let dry = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": true})),
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.text());
    let dry_json = dry.json();
    assert_eq!(
        dry_json["requires_confirm_entire_torrent"], true,
        "dropped raw file must still count toward explosion radius"
    );
    assert_eq!(dry_json["torrent_info"]["file_count"], 2);
    assert_eq!(dry_json["torrent_info"]["is_multi_file"], true);
    let blocked = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT, "{}", blocked.text());
    assert_eq!(
        blocked.json()["blocked_reason"],
        "multi_file_torrent_confirmation_required"
    );
    assert!(mock.has_hash(&pack_hash));
    assert!(file.exists());
}

#[tokio::test]
async fn truncated_downloader_list_is_not_online_confirmation_and_fails_closed() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-truncated-list").await;
    let (admin, _api_key) = app.bootstrap_admin("pttrunc").await;
    let dir = common::TempDir::new("truncated-root");
    let root_path = dir.path.join("movies");
    let bound_file = root_path.join("Bound (2020).mkv");
    write_file(&bound_file, b"bound");
    let mock = MockState::new();
    let bound_hash = hash(0x81);
    mock.push(MockTorrent::movie(
        &bound_hash,
        "Bound (2020).mkv",
        &root_path.to_string_lossy(),
    ));
    let base_url = spawn_qb(mock.clone()).await;
    create_downloader(
        &app,
        &admin.access_token,
        "qb-trunc",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Truncated List",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let bound = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Bound (2020).mkv"))
        .expect("bound item");
    assert_eq!(bound.downloader_id, Some(1));

    // 超过单次安全上限：列表不完整，绝不能当作“在线确认不存在”去清理绑定。
    for index in 1..=2000_u64 {
        let mut bulk = MockTorrent::movie(&format!("{index:040x}"), "bulk", "/downloads");
        bulk.id = i64::try_from(index + 1).unwrap_or(i64::MAX);
        mock.push(bulk);
    }
    let rescan = scan(&app, &admin.access_token, root_id).await;
    assert_eq!(rescan.status, StatusCode::OK, "{}", rescan.text());
    let bound_after = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.id == bound.id)
        .expect("bound item after truncated scan");
    assert_eq!(bound_after.downloader_id, Some(1));
    assert_eq!(
        bound_after.torrent_hash.as_deref(),
        Some(bound_hash.as_str())
    );

    // 未绑定条目在下载器列表不完整时不得直接删本地文件，无 force 必须 503。
    let loose_file = root_path.join("Loose (2020).mkv");
    write_file(&loose_file, b"loose");
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let loose = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Loose (2020).mkv"))
        .expect("loose item");
    let blocked = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", loose.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(
        blocked.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        blocked.text()
    );
    assert_eq!(blocked.json()["blocked_reason"], "downloader_unreachable");
    assert!(loose_file.exists());
    assert!(
        items_in_root(&app, root_id)
            .await
            .iter()
            .any(|item| item.id == loose.id)
    );
}

#[tokio::test]
async fn delete_library_only_removes_db_and_managed_dirs_but_not_source_or_torrent() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-delete-library-only").await;
    let (admin, _api_key) = app.bootstrap_admin("ptlib").await;
    let dir = common::TempDir::new("library-only-root");
    let root_path = dir.path.join("movies");
    let file = root_path.join("Keep Source (2020).mkv");
    write_file(&file, b"source stays");
    let mock = MockState::new();
    let torrent_hash = hash(0x31);
    mock.push(MockTorrent::movie(
        &torrent_hash,
        "Keep Source (2020).mkv",
        &root_path.to_string_lossy(),
    ));
    let base_url = spawn_qb(mock.clone()).await;
    create_downloader(
        &app,
        &admin.access_token,
        "qb-lib",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Library Only",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let item = items_in_root(&app, root_id).await.remove(0);
    let artwork_dir = app
        .state
        .managed_media_dir
        .join("artwork")
        .join(item.id.to_string());
    write_file(&artwork_dir.join("poster.jpg"), b"poster");

    let response = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "library_only", "dry_run": false})),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let body = response.json();
    assert_eq!(body["executed"], true);
    assert_eq!(body["deleted_item_ids"], json!([item.id]));
    assert_eq!(body["deleted_torrent"], false);
    assert_eq!(body["deleted_local_files"], 0);
    assert!(file.exists(), "library_only must not touch source file");
    assert!(
        mock.has_hash(&torrent_hash),
        "library_only must not touch downloader"
    );
    assert_eq!(mock.delete_count(), 0);
    assert!(!artwork_dir.exists(), "managed artwork dir must be cleaned");
    assert!(items_in_root(&app, root_id).await.is_empty());
    assert!(
        !response
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn delete_with_source_dry_run_multi_file_hr_offline_mount_and_force_guards() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-delete-guards").await;
    let (admin, _api_key) = app.bootstrap_admin("ptguard").await;
    let dir = common::TempDir::new("guards-root");
    let root_path = dir.path.join("tv");
    let episode_one = root_path.join("Show (2020) S01E01.mkv");
    let episode_two = root_path.join("Show (2020) S01E02.mkv");
    write_file(&episode_one, b"episode one");
    write_file(&episode_two, b"episode two");

    let mock = MockState::new();
    let pack_hash = hash(0x41);
    let mut pack = MockTorrent::movie(&pack_hash, "Show (2020) S01", &root_path.to_string_lossy());
    pack.files = vec![
        MockFile {
            name: "Show (2020) S01E01.mkv".to_owned(),
            size: 100,
            completed: 100,
        },
        MockFile {
            name: "Show (2020) S01E02.mkv".to_owned(),
            size: 100,
            completed: 100,
        },
    ];
    pack.total_size = 200;
    mock.push(pack);
    let base_url = spawn_qb(mock.clone()).await;
    let downloader_id = create_downloader(
        &app,
        &admin.access_token,
        "qb-guards",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(&app, &admin.access_token, "Guard TV", "mixed", &root_path).await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let items = items_in_root(&app, root_id).await;
    let leaves: Vec<_> = items
        .iter()
        .filter(|item| item.item_type == LibraryItemType::Episode)
        .collect();
    assert_eq!(leaves.len(), 2);
    assert_eq!(leaves[0].downloader_id, Some(downloader_id));
    assert_eq!(leaves[0].torrent_hash.as_deref(), Some(pack_hash.as_str()));
    let target = leaves[0].id;

    // dry_run：返回完整影响面与多文件确认要求，0 删除。
    let dry = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{target}/delete"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": true})),
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.text());
    let dry_json = dry.json();
    assert_eq!(dry_json["executed"], false);
    assert_eq!(dry_json["requires_confirm_entire_torrent"], true);
    assert_eq!(
        dry_json["affected_items"]
            .as_array()
            .expect("affected")
            .len(),
        2
    );
    assert_eq!(dry_json["torrent_info"]["file_count"], 2);
    assert_eq!(dry_json["torrent_info"]["is_multi_file"], true);
    assert!(episode_one.exists() && episode_two.exists());
    assert_eq!(mock.delete_count(), 0);

    // 未传 confirm_entire_torrent：409 且 0 删除。
    let blocked = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{target}/delete"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT, "{}", blocked.text());
    let blocked_json = blocked.json();
    assert_eq!(
        blocked_json["blocked_reason"],
        "multi_file_torrent_confirmation_required"
    );
    assert_eq!(blocked_json["executed"], false);
    assert_eq!(mock.delete_count(), 0);
    assert_eq!(items_in_root(&app, root_id).await.len(), items.len());

    // 离线：Fail-Closed 503，不回退删除本地文件。
    mock.set_online(false);
    let offline = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{target}/delete"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "mode": "with_source",
                "dry_run": false,
                "confirm_entire_torrent": true,
                "force": true
            })),
        )
        .await;
    assert_eq!(
        offline.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        offline.text()
    );
    assert_eq!(offline.json()["blocked_reason"], "downloader_unreachable");
    assert!(episode_one.exists() && episode_two.exists());
    assert_eq!(items_in_root(&app, root_id).await.len(), items.len());

    // 挂载设备不匹配：409 mount_mismatch，0 删除。
    mock.set_online(true);
    let root = app
        .state
        .library
        .get_root(root_id)
        .await
        .expect("root")
        .expect("root");
    let original_dev = root.root_dev;
    let wrong_dev = original_dev.map_or(1, |dev| dev + 1);
    app.state
        .library
        .set_root_dev(root_id, Some(wrong_dev))
        .await
        .expect("set wrong dev");
    let mismatch = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{target}/delete"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "mode": "with_source",
                "dry_run": false,
                "confirm_entire_torrent": true,
                "force": true
            })),
        )
        .await;
    assert_eq!(mismatch.status, StatusCode::CONFLICT, "{}", mismatch.text());
    assert_eq!(mismatch.json()["blocked_reason"], "mount_mismatch");
    assert!(episode_one.exists() && episode_two.exists());
    assert_eq!(mock.delete_count(), 0);
    app.state
        .library
        .set_root_dev(root_id, original_dev)
        .await
        .expect("restore dev");

    // 传入整包确认：整包受影响条目与种子一并清理。
    let executed = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{target}/delete"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "mode": "with_source",
                "dry_run": false,
                "confirm_entire_torrent": true
            })),
        )
        .await;
    assert_eq!(executed.status, StatusCode::OK, "{}", executed.text());
    let executed_json = executed.json();
    assert_eq!(executed_json["executed"], true);
    assert_eq!(executed_json["deleted_torrent"], true);
    assert_eq!(
        executed_json["deleted_item_ids"]
            .as_array()
            .expect("deleted")
            .len(),
        2
    );
    assert_eq!(executed_json["deleted_local_files"], 2);
    assert!(!mock.has_hash(&pack_hash));
    assert_eq!(mock.delete_count(), 1);
    assert!(
        mock.deletes.lock().expect("deletes")[0].1,
        "delete_files=true"
    );
    assert!(items_in_root(&app, root_id).await.is_empty());
    assert!(
        !executed
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );

    // H&R 未达标：dry-run 显示告警；未 force 409；force 放行。
    let hr_file = root_path.join("HR Movie (2022).mkv");
    write_file(&hr_file, b"hr movie");
    let hr_hash = hash(0x42);
    let mut hr_torrent = MockTorrent::movie(
        &hr_hash,
        "HR Movie (2022).mkv",
        &root_path.to_string_lossy(),
    );
    hr_torrent.id = 2;
    hr_torrent.ratio = 0.3;
    hr_torrent.seeding_time = 5 * 3600;
    mock.push(hr_torrent);
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let hr_item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("HR Movie (2022).mkv"))
        .expect("hr item");
    let hr_dry = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", hr_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": true})),
        )
        .await;
    assert_eq!(hr_dry.status, StatusCode::OK, "{}", hr_dry.text());
    let hr_dry_json = hr_dry.json();
    assert_eq!(hr_dry_json["requires_force"], true);
    assert!(
        !hr_dry_json["hr_warnings"]
            .as_array()
            .expect("warnings")
            .is_empty()
    );
    let hr_blocked = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", hr_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(
        hr_blocked.status,
        StatusCode::CONFLICT,
        "{}",
        hr_blocked.text()
    );
    assert_eq!(hr_blocked.json()["blocked_reason"], "pt_hr_guard_blocked");
    assert!(mock.has_hash(&hr_hash));
    assert!(hr_file.exists());
    let hr_forced = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", hr_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false, "force": true})),
        )
        .await;
    assert_eq!(hr_forced.status, StatusCode::OK, "{}", hr_forced.text());
    assert_eq!(hr_forced.json()["executed"], true);
    assert!(!mock.has_hash(&hr_hash));
    assert!(
        !hr_file.exists(),
        "mock downloader deletes file with delete_files=true"
    );
}

#[tokio::test]
async fn delete_local_single_file_refuses_symlink_and_keeps_siblings_and_parent() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-delete-local").await;
    let (admin, _api_key) = app.bootstrap_admin("ptlocal").await;
    let dir = common::TempDir::new("local-root");
    let root_path = dir.path.join("movies");
    let target = root_path.join("Local (2020).mkv");
    let sibling = root_path.join("Sibling (2020).mkv");
    write_file(&target, b"local movie");
    write_file(&sibling, b"sibling movie");
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Local Movies",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Local (2020).mkv"))
        .expect("local item");
    let response = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let body = response.json();
    assert_eq!(body["executed"], true);
    assert_eq!(body["deleted_torrent"], false);
    assert_eq!(body["deleted_local_files"], 1);
    assert!(!target.exists());
    assert!(sibling.exists(), "sibling file must remain");
    assert!(root_path.is_dir(), "parent directory must remain");
    assert!(
        !response
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );

    // symlink 逃逸：拒绝删除链接目标，也不删除 symlink 自身或 DB 行。
    let outside = dir.path.join("outside.mkv");
    write_file(&outside, b"outside secret");
    let symlink = root_path.join("Escape (2021).mkv");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &symlink).expect("symlink");
    let root = app
        .state
        .library
        .get_root(root_id)
        .await
        .expect("root")
        .expect("root");
    let inserted = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Escape (2021)",
            symlink.to_string_lossy(),
        ))
        .await
        .expect("insert symlink item");
    let escape_id = inserted.id;
    let escape = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{escape_id}/delete"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "with_source", "dry_run": false})),
        )
        .await;
    assert_eq!(
        escape.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        escape.text()
    );
    assert_eq!(escape.json()["blocked_reason"], "local_delete_failed");
    assert!(outside.exists(), "symlink target must never be deleted");
    assert!(symlink.exists(), "symlink itself must not be unlinked");
    assert!(
        items_in_root(&app, root_id)
            .await
            .iter()
            .any(|item| item.id == escape_id)
    );
}

#[tokio::test]
async fn delete_auth_roles_and_response_redaction() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-delete-auth").await;
    let (admin, _api_key) = app.bootstrap_admin("ptauth").await;
    let dir = common::TempDir::new("auth-root");
    let root_path = dir.path.join("movies");
    write_file(&root_path.join("Auth Movie (2020).mkv"), b"auth");
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Auth Movies",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let item_id = items_in_root(&app, root_id).await[0].id;
    let path = format!("/api/v1/library/items/{item_id}/delete");
    let body = json!({"mode": "library_only", "dry_run": true});

    let anonymous = app
        .request(Method::POST, &path, Auth::None, Some(&body))
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let alice = create_normal_user(&app, &admin.access_token, "alice").await;
    let forbidden = app
        .request(
            Method::POST,
            &path,
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    let cookie = app
        .request(
            Method::POST,
            &path,
            Auth::Cookie(&admin.cookie),
            Some(&body),
        )
        .await;
    assert_eq!(cookie.status, StatusCode::UNAUTHORIZED);
    let cookie_resource = app
        .request(
            Method::POST,
            &path,
            Auth::Cookie(&admin.cookie),
            Some(&body),
        )
        .await;
    assert_eq!(cookie_resource.status, StatusCode::UNAUTHORIZED);
    let api_key = app
        .request(Method::POST, &path, Auth::ApiKey(&_api_key), Some(&body))
        .await;
    assert_eq!(api_key.status, StatusCode::OK, "{}", api_key.text());
    assert!(
        !api_key
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );
    assert!(!api_key.text().contains(DOWNLOADER_PASSWORD));

    // 拒绝未知字段与虚拟父节点。
    let unknown = app
        .request(
            Method::POST,
            &path,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "library_only", "unexpected": true})),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    let virtual_item = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::Series,
            "Virtual Series",
            "virtual://series/tmdb/1",
        ))
        .await
        .expect("virtual series");
    let rejected = app
        .request(
            Method::POST,
            &format!("/api/v1/library/items/{}/delete", virtual_item.id),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"mode": "library_only"})),
        )
        .await;
    assert_eq!(rejected.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn orphans_inspect_and_clean_guards_and_hr_enforcement() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-orphans").await;
    let (admin, _api_key) = app.bootstrap_admin("ptorph").await;
    let dir = common::TempDir::new("orphans-root");
    let root_path = dir.path.join("movies");
    let active_file = root_path.join("Active (2020).mkv");
    let missing_file = root_path.join("Missing (2021).mkv");
    write_file(&active_file, b"active");
    write_file(&missing_file, b"missing");
    let mock = MockState::new();
    let active_hash = hash(0x51);
    mock.push(MockTorrent::movie(
        &active_hash,
        "Active (2020).mkv",
        &root_path.to_string_lossy(),
    ));
    let hr_hash = hash(0x52);
    let mut hr_torrent = MockTorrent::movie(&hr_hash, "Loose H&R", &root_path.to_string_lossy());
    hr_torrent.id = 2;
    hr_torrent.ratio = 0.2;
    hr_torrent.seeding_time = 3600;
    hr_torrent.files = vec![MockFile {
        name: "Loose.Other.mkv".to_owned(),
        size: 100,
        completed: 100,
    }];
    mock.push(hr_torrent);
    let downloading_hash = hash(0x53);
    let mut downloading = MockTorrent::movie(
        &downloading_hash,
        "Still Downloading",
        &root_path.to_string_lossy(),
    );
    downloading.id = 3;
    downloading.state = "downloading".to_owned();
    downloading.progress = 0.2;
    downloading.ratio = 0.0;
    downloading.seeding_time = 0;
    downloading.files = vec![MockFile {
        name: "Downloading.Other.mkv".to_owned(),
        size: 100,
        completed: 20,
    }];
    mock.push(downloading);
    let base_url = spawn_qb(mock.clone()).await;
    create_downloader(
        &app,
        &admin.access_token,
        "qb-orphans",
        "qbittorrent",
        &base_url,
    )
    .await;
    let root_id = create_root(
        &app,
        &admin.access_token,
        "Orphan Movies",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let active_item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Active (2020).mkv"))
        .expect("active item");
    let missing_item = items_in_root(&app, root_id)
        .await
        .into_iter()
        .find(|item| item.path.ends_with("Missing (2021).mkv"))
        .expect("missing item");
    let artwork_dir = app
        .state
        .managed_media_dir
        .join("artwork")
        .join(missing_item.id.to_string());
    write_file(&artwork_dir.join("poster.jpg"), b"poster");
    std::fs::remove_file(&missing_file).expect("remove missing source");
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );

    let inspected = app
        .request(
            Method::GET,
            "/api/v1/library/health/orphans",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(inspected.status, StatusCode::OK, "{}", inspected.text());
    let inspected_json = inspected.json();
    assert_eq!(
        inspected_json["missing_items"]
            .as_array()
            .expect("missing")
            .len(),
        1
    );
    assert_eq!(inspected_json["missing_items"][0]["id"], missing_item.id);
    assert_eq!(
        inspected_json["missing_items"][0]["relative_path"],
        "Missing (2021).mkv"
    );
    assert_eq!(
        inspected_json["missing_items"][0]["has_managed_artwork"],
        true
    );
    assert_eq!(
        inspected_json["missing_items"][0]["managed_subtitle_count"],
        0
    );
    let unlinked = inspected_json["unlinked_torrents"]
        .as_array()
        .expect("unlinked");
    assert_eq!(unlinked.len(), 1, "active-bound torrent must be excluded");
    assert_eq!(unlinked[0]["torrent_hash"], hr_hash);
    assert!(
        !unlinked[0]["hr_warnings"]
            .as_array()
            .expect("hr")
            .is_empty()
    );
    assert!(
        !inspected
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );

    // 拒绝通过 missing_item_ids 删除正常活跃条目。
    let reject_active = app
        .request(
            Method::POST,
            "/api/v1/library/health/orphans/clean",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"dry_run": false, "missing_item_ids": [active_item.id]})),
        )
        .await;
    assert_eq!(
        reject_active.status,
        StatusCode::CONFLICT,
        "{}",
        reject_active.text()
    );
    assert_eq!(reject_active.json()["code"], "missing_item_not_missing");
    assert!(active_file.exists());

    // 拒绝通过 unlinked_torrents 删除仍关联活跃条目的种子。
    let reject_linked = app
        .request(
            Method::POST,
            "/api/v1/library/health/orphans/clean",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "dry_run": false,
                "unlinked_torrents": [{"downloader_id": 1, "torrent_hash": active_hash, "delete_files": true}]
            })),
        )
        .await;
    assert_eq!(
        reject_linked.status,
        StatusCode::CONFLICT,
        "{}",
        reject_linked.text()
    );
    assert_eq!(
        reject_linked.json()["code"],
        "torrent_linked_to_active_item"
    );
    assert!(mock.has_hash(&active_hash));

    // 下载中种子不属于“已完成/做种中”的孤立种子，即使 force 也拒绝清理。
    let reject_downloading = app
        .request(
            Method::POST,
            "/api/v1/library/health/orphans/clean",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "dry_run": false,
                "force": true,
                "unlinked_torrents": [{"downloader_id": 1, "torrent_hash": downloading_hash, "delete_files": true}]
            })),
        )
        .await;
    assert_eq!(
        reject_downloading.status,
        StatusCode::CONFLICT,
        "{}",
        reject_downloading.text()
    );
    assert_eq!(
        reject_downloading.json()["code"],
        "torrent_not_unlinked_eligible"
    );
    assert!(mock.has_hash(&downloading_hash));

    // H&R 护栏：无论 delete_files true/false，未达标孤立种子未 force 必拦截。
    for delete_files in [true, false] {
        let blocked = app
            .request(
                Method::POST,
                "/api/v1/library/health/orphans/clean",
                Auth::Bearer(&admin.access_token),
                Some(&json!({
                    "dry_run": false,
                    "force": false,
                    "unlinked_torrents": [{"downloader_id": 1, "torrent_hash": hr_hash, "delete_files": delete_files}]
                })),
            )
            .await;
        assert_eq!(blocked.status, StatusCode::CONFLICT, "{}", blocked.text());
        assert_eq!(blocked.json()["blocked_reason"], "pt_hr_guard_blocked");
        assert_eq!(blocked.json()["executed"], false);
        assert!(mock.has_hash(&hr_hash));
    }
    let dry = app
        .request(
            Method::POST,
            "/api/v1/library/health/orphans/clean",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "dry_run": true,
                "unlinked_torrents": [{"downloader_id": 1, "torrent_hash": hr_hash, "delete_files": true}]
            })),
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.text());
    assert_eq!(dry.json()["executed"], false);
    assert_eq!(dry.json()["requires_force"], true);
    assert!(mock.has_hash(&hr_hash));

    // 显式 force + 失联条目清理：同步清理托管目录与 DB，移除种子。
    let cleaned = app
        .request(
            Method::POST,
            "/api/v1/library/health/orphans/clean",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "dry_run": false,
                "force": true,
                "missing_item_ids": [missing_item.id],
                "unlinked_torrents": [{"downloader_id": 1, "torrent_hash": hr_hash, "delete_files": true}]
            })),
        )
        .await;
    assert_eq!(cleaned.status, StatusCode::OK, "{}", cleaned.text());
    let cleaned_json = cleaned.json();
    assert_eq!(cleaned_json["executed"], true);
    assert_eq!(cleaned_json["deleted_item_ids"], json!([missing_item.id]));
    assert_eq!(cleaned_json["removed_torrents"][0]["torrent_hash"], hr_hash);
    assert!(!artwork_dir.exists());
    assert!(!mock.has_hash(&hr_hash));
    assert!(
        !items_in_root(&app, root_id)
            .await
            .iter()
            .any(|item| item.id == missing_item.id)
    );

    // 下载器离线：只读巡检仍 200 并返回脱敏告警，不阻断其他结果。
    mock.set_online(false);
    let offline = app
        .request(
            Method::GET,
            "/api/v1/library/health/orphans",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(offline.status, StatusCode::OK, "{}", offline.text());
    let offline_json = offline.json();
    assert!(
        !offline_json["downloader_warnings"]
            .as_array()
            .expect("warnings")
            .is_empty()
    );
    assert!(!offline.text().contains(DOWNLOADER_PASSWORD));
    assert!(
        !offline
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );

    // 批量上限与鉴权。
    let limited = app
        .request(
            Method::POST,
            "/api/v1/library/health/orphans/clean",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"missing_item_ids": (1..=501).collect::<Vec<_>>()})),
        )
        .await;
    assert_eq!(limited.status, StatusCode::UNPROCESSABLE_ENTITY);
    let unauth = app
        .request(
            Method::GET,
            "/api/v1/library/health/orphans",
            Auth::None,
            None,
        )
        .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    let alice = create_normal_user(&app, &admin.access_token, "bob").await;
    let forbidden = app
        .request(
            Method::GET,
            "/api/v1/library/health/orphans",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn mcp_library_safety_tools_scopes_superuser_and_sanitized_output() {
    let _guard = SCAN_LOCK.lock().await;
    let app = TestApp::new("pt-mcp-safety").await;
    let (admin, _api_key) = app.bootstrap_admin("ptmcp").await;
    let dir = common::TempDir::new("mcp-root");
    let root_path = dir.path.join("movies");
    write_file(&root_path.join("MCP Movie (2020).mkv"), b"mcp");
    let root_id = create_root(
        &app,
        &admin.access_token,
        "MCP Movies",
        "movies",
        &root_path,
    )
    .await;
    assert_eq!(
        scan(&app, &admin.access_token, root_id).await.status,
        StatusCode::OK
    );
    let item_id = items_in_root(&app, root_id).await[0].id;

    let admin_key = create_mcp_key(
        &app,
        &admin.access_token,
        &["library:read", "library:write"],
    )
    .await;
    let inspect = mcp_request(
        &app,
        Auth::Bearer(&admin_key),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "inspect_library_orphans", "arguments": {}}
        }),
    )
    .await;
    assert_eq!(inspect.status, StatusCode::OK, "{}", inspect.text());
    let inspect_text = inspect.text();
    assert!(!inspect_text.contains(root_path.to_string_lossy().as_ref()));
    assert!(!inspect_text.contains(DOWNLOADER_PASSWORD));

    let dry_delete = mcp_request(
        &app,
        Auth::Bearer(&admin_key),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "delete_library_item",
                "arguments": {"item_id": item_id, "mode": "library_only", "dry_run": true}
            }
        }),
    )
    .await;
    assert_eq!(dry_delete.status, StatusCode::OK, "{}", dry_delete.text());
    assert!(
        !dry_delete
            .text()
            .contains(root_path.to_string_lossy().as_ref())
    );

    let dry_clean = mcp_request(
        &app,
        Auth::Bearer(&admin_key),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "clean_library_orphans",
                "arguments": {"dry_run": true, "force": false, "missing_item_ids": [], "unlinked_torrents": []}
            }
        }),
    )
    .await;
    assert_eq!(dry_clean.status, StatusCode::OK, "{}", dry_clean.text());

    // 缺少写 scope 的 Key 无法调用写工具。
    let read_only_key = create_mcp_key(&app, &admin.access_token, &["library:read"]).await;
    let wrong_scope = mcp_request(
        &app,
        Auth::Bearer(&read_only_key),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "delete_library_item",
                "arguments": {"item_id": item_id, "mode": "library_only", "dry_run": true}
            }
        }),
    )
    .await;
    assert!(
        wrong_scope.status == StatusCode::FORBIDDEN
            || wrong_scope.json()["error"]["code"] == -32603
            || wrong_scope.json()["error"]["code"] == -32602
            || wrong_scope.json().get("error").is_some(),
        "{}",
        wrong_scope.text()
    );

    // 普通用户即使持有 library:* scope 也因 superuser_only 被拒。
    let alice = create_normal_user(&app, &admin.access_token, "alice").await;
    let alice_key_response = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"name": "alice-lib", "scopes": ["library:read", "library:write"]})),
        )
        .await;
    assert_eq!(
        alice_key_response.status,
        StatusCode::CREATED,
        "{}",
        alice_key_response.text()
    );
    let alice_key = alice_key_response.json()["raw_key"]
        .as_str()
        .expect("alice raw key")
        .to_owned();
    let denied = mcp_request(
        &app,
        Auth::Bearer(&alice_key),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "inspect_library_orphans",
                "arguments": {}
            }
        }),
    )
    .await;
    assert!(
        denied.status == StatusCode::FORBIDDEN || denied.json().get("error").is_some(),
        "{}",
        denied.text()
    );

    // 未知字段被 JSON Schema 拒绝。
    let unknown = mcp_request(
        &app,
        Auth::Bearer(&admin_key),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "delete_library_item",
                "arguments": {"item_id": item_id, "mode": "library_only", "extra": 1}
            }
        }),
    )
    .await;
    assert!(unknown.json().get("error").is_some());
}
