//! Phase 8B：内置 Audiobookshelf（有声书）服务器端到端集成测试。
//!
//! 覆盖真实 M4B 扫描（嵌入章节 + 多文件文件夹章节合成）、登录/会话/撤销/版本失效、
//! 限流、Bearer 与受限 `?token=` 回退 fail-closed、媒体库分页/搜索/个性化、条目详情、
//! 嵌入与文件夹封面 ETag 304、DirectPlay 播放会话（`playMethod: 0`）、Range 206 直连、
//! 进度同步与跨用户隔离、禁用根目录 404、信号量许可绑定响应体等。

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode, header};
use common::{
    Auth, HttpResponse, Session, TestApp, execute_router, protocol_request, synthetic_m4b,
    synthetic_m4b_with_cover,
};
use omni_storage::{
    AudiobookProgress, LibraryItemType, LibraryRootKind, NewLibraryItem, NewLibraryRoot, NewUser,
    hash_password,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

const ADMIN_PASSWORD: &str = "AdminPass123!";
const BOB_PASSWORD: &str = "BobPass123!";

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn jpeg_bytes(label: &[u8]) -> Vec<u8> {
    let mut bytes = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01,
    ];
    bytes.extend_from_slice(label);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

struct Fixture {
    app: TestApp,
    session: Session,
    admin_id: i64,
    base: PathBuf,
    books_dir: PathBuf,
    root_id: i64,
    disabled_root: i64,
    solo_id: i64,
    saga_id: i64,
    solo_bytes: Vec<u8>,
    track_one_bytes: Vec<u8>,
    track_two_bytes: Vec<u8>,
    track_three_bytes: Vec<u8>,
    embedded_cover: Vec<u8>,
    folder_cover: Vec<u8>,
}

async fn create_root(
    app: &TestApp,
    session: &Session,
    name: &str,
    kind: &str,
    path: &Path,
    enabled: bool,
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
                "enabled": enabled,
            })),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::CREATED,
        "create root failed: {}",
        response.text()
    );
    response.json()["id"].as_i64().expect("root id")
}

static SCAN_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

async fn scan_root(app: &TestApp, session: &Session, root_id: i64) -> Value {
    // 扫描互斥锁按 root_id 进程级共享；并行测试库的自增 root_id 可能相同，需串行化。
    let lock = SCAN_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let response = app
        .request(
            Method::POST,
            &format!("/api/v1/library/roots/{root_id}/scan"),
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "scan failed: {}",
        response.text()
    );
    response.json()
}

async fn setup_fixture(label: &str) -> Fixture {
    let app = TestApp::new(label).await;
    let (session, _api_key) = app.bootstrap_admin(label).await;
    let admin_id = session.user["id"].as_i64().expect("admin id");
    let base = std::fs::canonicalize(&app._dir.path).expect("canonical base");
    let books_dir = base.join("books");
    let author_dir = books_dir.join("Author");
    let saga_dir = books_dir.join("Saga");
    let disabled_dir = base.join("disabled-books");
    for dir in [&author_dir, &saga_dir, &disabled_dir] {
        std::fs::create_dir_all(dir).expect("create fixture dir");
    }

    let embedded_cover = jpeg_bytes(b"SOLO-EMBEDDED-COVER");
    let folder_cover = jpeg_bytes(b"SAGA-FOLDER-COVER");
    let solo_bytes = synthetic_m4b_with_cover(
        600,
        &[(0.0, "Chapter One"), (300.0, "Chapter Two")],
        &embedded_cover,
    );
    let track_one_bytes = synthetic_m4b(100, &[(0.0, "Part A"), (40.0, "Part B")]);
    let track_two_bytes = synthetic_m4b(120, &[]);
    let track_three_bytes = synthetic_m4b(80, &[]);
    std::fs::write(author_dir.join("Book.m4b"), &solo_bytes).expect("write solo");
    std::fs::write(saga_dir.join("01.m4b"), &track_one_bytes).expect("write track 1");
    std::fs::write(saga_dir.join("02.m4b"), &track_two_bytes).expect("write track 2");
    std::fs::write(saga_dir.join("03.m4b"), &track_three_bytes).expect("write track 3");
    std::fs::write(saga_dir.join("cover.jpg"), &folder_cover).expect("write folder cover");

    let root_id = create_root(&app, &session, "Audiobooks", "audiobooks", &books_dir, true).await;
    let disabled_root = create_root(
        &app,
        &session,
        "Disabled Books",
        "audiobooks",
        &disabled_dir,
        false,
    )
    .await;
    let stats = scan_root(&app, &session, root_id).await;
    assert_eq!(stats["errors"], 0, "scan errors: {stats}");
    assert_eq!(stats["files_seen"], 4, "scan files: {stats}");
    assert_eq!(stats["items_added"], 5, "scan items: {stats}");

    let library = app.state.library.clone();
    let books = library
        .list_items(&omni_storage::LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            item_types: vec![LibraryItemType::Audiobook],
            ..Default::default()
        })
        .await
        .expect("list audiobooks");
    let solo = books
        .iter()
        .find(|item| item.title == "Book")
        .unwrap_or_else(|| panic!("solo book missing: {books:?}"));
    let saga = books
        .iter()
        .find(|item| item.title == "Saga")
        .unwrap_or_else(|| panic!("saga book missing: {books:?}"));
    assert_eq!(books.len(), 2);

    Fixture {
        app,
        session,
        admin_id,
        base,
        books_dir,
        root_id,
        disabled_root,
        solo_id: solo.id,
        saga_id: saga.id,
        solo_bytes,
        track_one_bytes,
        track_two_bytes,
        track_three_bytes,
        embedded_cover,
        folder_cover,
    }
}

async fn abs_send(
    router: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> HttpResponse {
    let mut headers: Vec<(&str, String)> = Vec::new();
    if let Some(token) = token {
        headers.push(("authorization", format!("Bearer {token}")));
    }
    let mut raw_headers: Vec<(&str, &str)> = Vec::new();
    for (name, value) in &headers {
        raw_headers.push((name, value.as_str()));
    }
    if body.is_some() {
        raw_headers.push(("content-type", "application/json"));
    }
    let bytes = body
        .map(|value| serde_json::to_vec(&value).expect("body serializes"))
        .unwrap_or_default();
    let request = protocol_request(method, path, &raw_headers, bytes);
    execute_router(router, request).await
}

async fn abs_send_raw(
    router: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> HttpResponse {
    let request = protocol_request(method, path, headers, body);
    execute_router(router, request).await
}

async fn login(router: &Router, username: &str, password: &str) -> HttpResponse {
    abs_send(
        router,
        Method::POST,
        "/login",
        None,
        Some(json!({"username": username, "password": password})),
    )
    .await
}

async fn admin_token(router: &Router) -> String {
    let response = login(router, "admin", ADMIN_PASSWORD).await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "login failed: {}",
        response.text()
    );
    response.json()["user"]["token"]
        .as_str()
        .expect("login token")
        .to_owned()
}

async fn create_bob(app: &TestApp) -> i64 {
    app.state
        .users
        .create(&NewUser {
            name: "bob-abs".to_owned(),
            email: None,
            hashed_password: Some(hash_password(BOB_PASSWORD).expect("hash bob")),
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("create bob")
        .id
}

#[tokio::test]
async fn login_sessions_authorize_revocation_and_version_bump() {
    let fixture = setup_fixture("p8b-abs-auth").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);

    // /status 公开且不泄露路径/令牌。
    let status = abs_send(&router, Method::GET, "/status", None, None).await;
    assert_eq!(status.status, StatusCode::OK);
    let status_json = status.json();
    assert_eq!(status_json["app"], "OmniPilot");
    assert_eq!(status_json["isInit"], true);
    assert_eq!(status_json["language"], "zh-cn");
    assert!(status_json["serverVersion"].is_string());
    assert!(
        !status
            .text()
            .contains(&fixture.base.to_string_lossy().to_string())
    );

    // 错误凭据 / 未知用户 → 401，响应不泄露输入。
    let wrong = login(&router, "admin", "definitely-wrong-password").await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert!(wrong.json()["error"].is_string());
    assert!(!wrong.text().contains("definitely-wrong-password"));
    let unknown = login(&router, "nobody", ADMIN_PASSWORD).await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    let extra_field = abs_send(
        &router,
        Method::POST,
        "/login",
        None,
        Some(json!({"username": "admin", "password": ADMIN_PASSWORD, "extra": 1})),
    )
    .await;
    assert_eq!(extra_field.status, StatusCode::BAD_REQUEST);

    // 正常登录：no-store、一次性明文 token、数据库仅存 SHA-256 摘要。
    let response = login(&router, "admin", ADMIN_PASSWORD).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(
        response
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = response.json();
    let token = body["user"]["token"].as_str().expect("token").to_owned();
    assert!(token.len() >= 40);
    assert_eq!(body["user"]["username"], "admin");
    assert_eq!(body["user"]["type"], "admin");
    assert_eq!(body["user"]["isActive"], true);
    assert_eq!(body["user"]["id"], fixture.admin_id.to_string());
    assert_eq!(body["user"]["permissions"]["download"], true);
    assert_eq!(body["userDefaultLibraryId"], fixture.root_id.to_string());
    assert_eq!(body["serverSettings"]["language"], "zh-cn");
    let (stored_hash, stored_token): (String, String) =
        sqlx::query_as("SELECT token_hash, token_hash FROM abs_sessions WHERE user_id = ?")
            .bind(fixture.admin_id)
            .fetch_one(app.state.db.pool())
            .await
            .expect("session row");
    assert_eq!(stored_hash, sha256_hex(token.as_bytes()));
    assert!(!stored_token.contains(&token));

    // /api/authorize 与 /api/me。
    let authorize = abs_send(&router, Method::POST, "/api/authorize", Some(&token), None).await;
    assert_eq!(authorize.status, StatusCode::OK);
    assert_eq!(
        authorize
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let authorize_json = authorize.json();
    assert_eq!(authorize_json["user"]["username"], "admin");
    assert!(authorize_json["user"]["token"].is_null());
    assert_eq!(
        authorize_json["userDefaultLibraryId"],
        fixture.root_id.to_string()
    );

    let me = abs_send(&router, Method::GET, "/api/me", Some(&token), None).await;
    assert_eq!(me.status, StatusCode::OK);
    let me_json = me.json();
    assert_eq!(me_json["user"]["username"], "admin");
    assert!(
        me_json["mediaProgress"]
            .as_array()
            .expect("progress")
            .is_empty()
    );

    // 非媒体端点不接受 ?token=；无令牌 401。
    let query_token = abs_send(
        &router,
        Method::GET,
        &format!("/api/me?token={token}"),
        None,
        None,
    )
    .await;
    assert_eq!(query_token.status, StatusCode::UNAUTHORIZED);
    let no_token = abs_send(&router, Method::GET, "/api/me", None, None).await;
    assert_eq!(no_token.status, StatusCode::UNAUTHORIZED);

    // /logout 立即撤销当前 Bearer 会话。
    let logout_token = admin_token(&router).await;
    let logout = abs_send(&router, Method::POST, "/logout", Some(&logout_token), None).await;
    assert!(
        logout.status == StatusCode::OK || logout.status == StatusCode::NO_CONTENT,
        "logout failed: {}",
        logout.text()
    );
    let after_logout = abs_send(&router, Method::GET, "/api/me", Some(&logout_token), None).await;
    assert_eq!(after_logout.status, StatusCode::UNAUTHORIZED);

    // 每个用户最多保留 32 个会话（登录时裁剪最旧会话）。
    for _ in 0..35 {
        let extra = login(&router, "admin", ADMIN_PASSWORD).await;
        assert_eq!(extra.status, StatusCode::OK, "{}", extra.text());
    }
    let session_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM abs_sessions WHERE user_id = ?")
            .bind(fixture.admin_id)
            .fetch_one(app.state.db.pool())
            .await
            .expect("count sessions");
    assert_eq!(session_count, 32);

    // 主用户 token_version 递增后所有既有 ABS 会话立即失效。
    let fresh = admin_token(&router).await;
    assert_eq!(
        abs_send(&router, Method::GET, "/api/me", Some(&fresh), None)
            .await
            .status,
        StatusCode::OK
    );
    assert!(
        app.state
            .users
            .bump_token_version(fixture.admin_id)
            .await
            .expect("bump token version")
    );
    let stale = abs_send(&router, Method::GET, "/api/me", Some(&fresh), None).await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED);
    let stale_authorize =
        abs_send(&router, Method::POST, "/api/authorize", Some(&fresh), None).await;
    assert_eq!(stale_authorize.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_throttle_locks_after_repeated_failures() {
    let fixture = setup_fixture("p8b-abs-lock").await;
    let router = omni_server::build_abs_app(&fixture.app.state);
    for _ in 0..5 {
        let failed = login(&router, "admin", "wrong-password").await;
        if failed.status == StatusCode::OK {
            panic!("wrong password must never succeed");
        }
        assert!(
            failed.status == StatusCode::UNAUTHORIZED
                || failed.status == StatusCode::TOO_MANY_REQUESTS
        );
    }
    let locked = login(&router, "admin", ADMIN_PASSWORD).await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(locked.headers.get(header::RETRY_AFTER).is_some());
    assert!(locked.json()["error"].is_string());
    assert!(!locked.text().contains(ADMIN_PASSWORD));
}

#[tokio::test]
async fn libraries_items_search_and_personalized_shelves() {
    let fixture = setup_fixture("p8b-abs-libs").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);
    let token = admin_token(&router).await;
    let base_text = fixture.base.to_string_lossy().to_string();

    // 扫描布局：单文件 Audiobook + 文件夹父 Audiobook + 3 个有序子 Audio。
    let library = app.state.library.clone();
    let solo = library
        .get_item(fixture.solo_id)
        .await
        .expect("get solo")
        .expect("solo row");
    assert_eq!(solo.item_type, LibraryItemType::Audiobook);
    assert_eq!(solo.container.as_deref(), Some("m4b"));
    assert_eq!(solo.chapters.len(), 2);
    assert_eq!(solo.chapters[0].title, "Chapter One");
    assert_eq!(solo.chapters[1].title, "Chapter Two");
    assert_eq!(solo.duration_ticks, Some(600 * 10_000_000));
    let saga = library
        .get_item(fixture.saga_id)
        .await
        .expect("get saga")
        .expect("saga row");
    assert_eq!(saga.item_type, LibraryItemType::Audiobook);
    assert_eq!(saga.container, None);
    assert_eq!(saga.path, fixture.books_dir.join("Saga").to_string_lossy());
    assert_eq!(saga.duration_ticks, Some(300 * 10_000_000));
    let chapter_titles: Vec<&str> = saga
        .chapters
        .iter()
        .map(|chapter| chapter.title.as_str())
        .collect();
    assert_eq!(chapter_titles, vec!["Part A", "Part B", "02", "03"]);
    let chapter_starts: Vec<i64> = saga
        .chapters
        .iter()
        .map(|chapter| chapter.start_ticks)
        .collect();
    assert_eq!(
        chapter_starts,
        vec![0, 40 * 10_000_000, 100 * 10_000_000, 220 * 10_000_000]
    );
    let children = library
        .list_items(&omni_storage::LibraryItemFilter {
            parent_id: Some(fixture.saga_id),
            item_types: vec![LibraryItemType::Audio],
            ..Default::default()
        })
        .await
        .expect("list children");
    assert_eq!(children.len(), 3);
    let episodes: Vec<Option<i64>> = children.iter().map(|child| child.episode_number).collect();
    assert_eq!(episodes, vec![Some(1), Some(2), Some(3)]);
    assert_eq!(children[0].duration_ticks, Some(100 * 10_000_000));
    assert_eq!(children[1].duration_ticks, Some(120 * 10_000_000));
    assert_eq!(children[2].duration_ticks, Some(80 * 10_000_000));

    // 跨类型隔离：music 根目录不得出现在 ABS 媒体库列表中。
    let music_dir = fixture.base.join("music-not-abs");
    std::fs::create_dir_all(&music_dir).expect("create music dir");
    let music_root = create_root(
        app,
        &fixture.session,
        "Music Not ABS",
        "music",
        &music_dir,
        true,
    )
    .await;
    // 有声书根目录拒绝 strm_enabled。
    let strm_dir = fixture.base.join("books-strm");
    std::fs::create_dir_all(&strm_dir).expect("create strm dir");
    let rejected = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&fixture.session.access_token),
            Some(&json!({
                "name": "Books With Strm",
                "kind": "audiobooks",
                "path": strm_dir.to_string_lossy(),
                "strm_enabled": true,
                "strm_allowed_hosts": ["*"],
            })),
        )
        .await;
    assert_eq!(
        rejected.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "audiobooks roots must reject strm_enabled: {}",
        rejected.text()
    );

    // /api/libraries：仅启用有声书根，mediaType=book，不含绝对路径。
    let libraries = abs_send(&router, Method::GET, "/api/libraries", Some(&token), None).await;
    assert_eq!(libraries.status, StatusCode::OK);
    let libraries_text = libraries.text();
    assert!(!libraries_text.contains(&base_text));
    let libraries_json: Value = serde_json::from_str(&libraries_text).expect("libraries json");
    let list = libraries_json["libraries"].as_array().expect("libraries");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], fixture.root_id.to_string());
    let music_root_id = music_root.to_string();
    assert!(
        !list
            .iter()
            .any(|library| library["id"].as_str() == Some(music_root_id.as_str())),
        "music root must never be exposed by the audiobookshelf server"
    );
    assert_eq!(list[0]["name"], "Audiobooks");
    assert_eq!(list[0]["mediaType"], "book");
    assert_eq!(list[0]["provider"], "local");

    let single_library = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}", fixture.root_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(single_library.status, StatusCode::OK);
    assert_eq!(single_library.json()["id"], fixture.root_id.to_string());
    let missing_library = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}", fixture.disabled_root),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(missing_library.status, StatusCode::NOT_FOUND);

    // /items：分页（默认 50，上限 200，page 从 0 开始）与元数据。
    let items = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/items", fixture.root_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(items.status, StatusCode::OK);
    let items_text = items.text();
    assert!(
        !items_text.contains(&base_text),
        "absolute path leaked: {items_text}"
    );
    let items_json: Value = serde_json::from_str(&items_text).expect("items json");
    assert_eq!(items_json["total"], 2);
    assert_eq!(items_json["page"], 0);
    assert_eq!(items_json["limit"], 50);
    let results = items_json["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    let solo_id_text = fixture.solo_id.to_string();
    let solo_entry = results
        .iter()
        .find(|entry| entry["id"].as_str() == Some(solo_id_text.as_str()))
        .expect("solo in list");
    assert_eq!(solo_entry["path"], "Author/Book.m4b");
    assert_eq!(solo_entry["mediaType"], "book");
    assert_eq!(solo_entry["media"]["metadata"]["title"], "Book");
    assert_eq!(solo_entry["media"]["duration"], 600.0);
    assert_eq!(solo_entry["media"]["numTracks"], 1);
    assert_eq!(solo_entry["media"]["numChapters"], 2);
    let saga_id_text = fixture.saga_id.to_string();
    let saga_entry = results
        .iter()
        .find(|entry| entry["id"].as_str() == Some(saga_id_text.as_str()))
        .expect("saga in list");
    assert_eq!(saga_entry["path"], "Saga");
    assert_eq!(saga_entry["media"]["metadata"]["title"], "Saga");
    assert_eq!(saga_entry["media"]["duration"], 300.0);
    assert_eq!(saga_entry["media"]["numTracks"], 3);
    assert_eq!(saga_entry["media"]["numChapters"], 4);

    let page0 = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/items?limit=1&page=0", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert_eq!(page0["results"].as_array().expect("results").len(), 1);
    assert_eq!(page0["total"], 2);
    assert_eq!(page0["page"], 0);
    assert_eq!(page0["limit"], 1);
    let page1 = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/items?limit=1&page=1", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert_eq!(page1["results"].as_array().expect("results").len(), 1);
    assert_ne_json_id(&page0["results"][0]["id"], &page1["results"][0]["id"]);
    let clamped = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/items?limit=999", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert_eq!(clamped["limit"], 200);
    let out_of_range = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/items?limit=1&page=99", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert!(
        out_of_range["results"]
            .as_array()
            .expect("results")
            .is_empty()
    );

    // /search：大小写不敏感，返回 book 数组与其他空桶。
    let search = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=sAgA", fixture.root_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(search.status, StatusCode::OK);
    let search_json = search.json();
    let books = search_json["book"].as_array().expect("book array");
    assert_eq!(books.len(), 1);
    assert_eq!(books[0]["id"], fixture.saga_id.to_string());
    assert_eq!(search_json["authors"], json!([]));
    assert_eq!(search_json["series"], json!([]));
    assert_eq!(search_json["tags"], json!([]));
    assert_eq!(search_json["genres"], json!([]));
    assert_eq!(search_json["narrators"], json!([]));
    let no_match = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=zzzz-no-match", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert_eq!(no_match["book"], json!([]));
    let clamped_search = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=book&limit=999", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert_eq!(clamped_search["book"].as_array().expect("books").len(), 1);

    // /personalized：continue-listening + recently-added 两个书架。
    let personalized = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", fixture.root_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(personalized.status, StatusCode::OK);
    let shelves = personalized.json();
    let shelves = shelves["shelves"].as_array().expect("shelves");
    let ids: Vec<&str> = shelves
        .iter()
        .filter_map(|shelf| shelf["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["continue-listening", "recently-added"]);
    let recently = shelves
        .iter()
        .find(|shelf| shelf["id"] == "recently-added")
        .expect("recently-added shelf");
    assert_eq!(recently["entities"].as_array().expect("entities").len(), 2);
    let continuing = shelves
        .iter()
        .find(|shelf| shelf["id"] == "continue-listening")
        .expect("continue shelf");
    assert!(
        continuing["entities"]
            .as_array()
            .expect("entities")
            .is_empty()
    );
}

fn assert_ne_json_id(left: &Value, right: &Value) {
    assert_ne!(left, right, "pagination pages must return distinct items");
}

#[tokio::test]
async fn item_detail_cover_play_and_direct_play_file() {
    let fixture = setup_fixture("p8b-abs-media").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);
    let token = admin_token(&router).await;
    let base_text = fixture.base.to_string_lossy().to_string();

    // 单文件条目详情（include=progress 时输出 userMediaProgress: null）。
    let detail = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}?include=progress", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    let detail_text = detail.text();
    assert!(
        !detail_text.contains(&base_text),
        "absolute path leaked: {detail_text}"
    );
    let detail_json: Value = serde_json::from_str(&detail_text).expect("detail json");
    assert_eq!(detail_json["id"], fixture.solo_id.to_string());
    assert_eq!(detail_json["libraryId"], fixture.root_id.to_string());
    assert_eq!(detail_json["mediaType"], "book");
    assert_eq!(detail_json["path"], "Author/Book.m4b");
    assert!(detail_json["userMediaProgress"].is_null());
    let media = &detail_json["media"];
    assert_eq!(media["duration"], 600.0);
    assert_eq!(media["numTracks"], 1);
    assert_eq!(media["numChapters"], 2);
    assert_eq!(media["chapters"][0]["start"], 0.0);
    assert_eq!(media["chapters"][0]["end"], 300.0);
    assert_eq!(media["chapters"][0]["title"], "Chapter One");
    assert_eq!(media["chapters"][1]["start"], 300.0);
    assert_eq!(media["chapters"][1]["end"], 600.0);
    assert_eq!(media["chapters"][1]["title"], "Chapter Two");
    let audio_files = media["audioFiles"].as_array().expect("audioFiles");
    assert_eq!(audio_files.len(), 1);
    assert_eq!(audio_files[0]["ino"], 0);
    assert_eq!(audio_files[0]["filename"], "Book.m4b");
    assert_eq!(audio_files[0]["ext"], "m4b");
    assert_eq!(audio_files[0]["mimeType"], "audio/mp4");
    assert_eq!(audio_files[0]["duration"], 600.0);
    assert_eq!(audio_files[0]["size"], fixture.solo_bytes.len() as i64);
    let tracks = media["tracks"].as_array().expect("tracks");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["index"], 0);
    assert_eq!(tracks[0]["start"], 0.0);
    assert_eq!(
        tracks[0]["contentUrl"],
        format!("/api/items/{}/file/0", fixture.solo_id)
    );

    let detail_no_progress = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert!(
        detail_no_progress.json().get("userMediaProgress").is_none(),
        "userMediaProgress must only appear with include=progress"
    );

    // 多文件条目详情：audioFiles/tracks/chapters 与章节偏移一致。
    let saga_detail = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}", fixture.saga_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(saga_detail.status, StatusCode::OK);
    let saga_json = saga_detail.json();
    assert_eq!(saga_json["path"], "Saga");
    let saga_media = &saga_json["media"];
    assert_eq!(saga_media["duration"], 300.0);
    assert_eq!(saga_media["numTracks"], 3);
    assert_eq!(saga_media["numChapters"], 4);
    let saga_audio_files = saga_media["audioFiles"].as_array().expect("audioFiles");
    let filenames: Vec<&str> = saga_audio_files
        .iter()
        .filter_map(|file| file["filename"].as_str())
        .collect();
    assert_eq!(filenames, vec!["01.m4b", "02.m4b", "03.m4b"]);
    let saga_tracks = saga_media["tracks"].as_array().expect("tracks");
    assert_eq!(saga_tracks.len(), 3);
    assert_eq!(saga_tracks[0]["start"], 0.0);
    assert_eq!(saga_tracks[1]["start"], 100.0);
    assert_eq!(saga_tracks[2]["start"], 220.0);
    assert_eq!(
        saga_tracks[1]["contentUrl"],
        format!("/api/items/{}/file/1", fixture.saga_id)
    );
    let saga_chapters = saga_media["chapters"].as_array().expect("chapters");
    let saga_chapter_titles: Vec<&str> = saga_chapters
        .iter()
        .filter_map(|chapter| chapter["title"].as_str())
        .collect();
    assert_eq!(saga_chapter_titles, vec!["Part A", "Part B", "02", "03"]);
    assert_eq!(saga_chapters[2]["start"], 100.0);
    assert_eq!(saga_chapters[3]["start"], 220.0);

    // 嵌入封面（M4B covr）+ ETag 304 + Cache-Control。
    let cover = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}/cover", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(cover.status, StatusCode::OK, "{}", cover.text());
    assert_eq!(
        cover
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        cover
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("private, max-age=3600")
    );
    let etag = cover
        .headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_owned();
    assert_eq!(cover.bytes, fixture.embedded_cover);
    let not_modified = abs_send_raw(
        &router,
        Method::GET,
        &format!("/api/items/{}/cover", fixture.solo_id),
        &[
            ("authorization", &format!("Bearer {token}")),
            ("if-none-match", etag.as_str()),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);
    assert!(not_modified.bytes.is_empty());

    // 文件夹封面 cover.jpg。
    let folder_cover = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}/cover", fixture.saga_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        folder_cover.status,
        StatusCode::OK,
        "{}",
        folder_cover.text()
    );
    assert_eq!(folder_cover.bytes, fixture.folder_cover);

    // 媒体端点允许单个 ?token=，但显式无效 Authorization 绝不回退到 ?token=。
    let query_token = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}/file/0?token={token}", fixture.solo_id),
        None,
        None,
    )
    .await;
    assert_eq!(query_token.status, StatusCode::OK);
    assert_eq!(query_token.bytes, fixture.solo_bytes);
    let invalid_header_with_query = abs_send_raw(
        &router,
        Method::GET,
        &format!("/api/items/{}/file/0?token={token}", fixture.solo_id),
        &[("authorization", "Bearer invalid-token")],
        Vec::new(),
    )
    .await;
    assert_eq!(
        invalid_header_with_query.status,
        StatusCode::UNAUTHORIZED,
        "explicit invalid Authorization must never fall back to ?token="
    );
    let duplicate_token = abs_send(
        &router,
        Method::GET,
        &format!(
            "/api/items/{}/file/0?token={token}&token={token}",
            fixture.solo_id
        ),
        None,
        None,
    )
    .await;
    assert_eq!(duplicate_token.status, StatusCode::UNAUTHORIZED);
    let query_token_cover = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}/cover?token={token}", fixture.solo_id),
        None,
        None,
    )
    .await;
    assert_eq!(query_token_cover.status, StatusCode::OK);

    // POST /play：DirectPlay playMethod=0，零转码，audioTracks/chapters 完整。
    let play = abs_send(
        &router,
        Method::POST,
        &format!("/api/items/{}/play", fixture.solo_id),
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(play.status, StatusCode::OK, "{}", play.text());
    let play_json = play.json();
    assert_eq!(play_json["playMethod"], 0);
    assert_eq!(play_json["mediaType"], "book");
    assert_eq!(play_json["libraryItemId"], fixture.solo_id.to_string());
    assert_eq!(play_json["duration"], 600.0);
    assert_eq!(play_json["currentTime"], 0.0);
    assert_eq!(play_json["chapters"].as_array().expect("chapters").len(), 2);
    let audio_tracks = play_json["audioTracks"].as_array().expect("audioTracks");
    assert_eq!(audio_tracks.len(), 1);
    assert_eq!(
        audio_tracks[0]["contentUrl"],
        format!("/api/items/{}/file/0", fixture.solo_id)
    );
    assert_eq!(audio_tracks[0]["mimeType"], "audio/mp4");
    let saga_play = abs_send(
        &router,
        Method::POST,
        &format!("/api/items/{}/play", fixture.saga_id),
        Some(&token),
        Some(json!({})),
    )
    .await;
    assert_eq!(saga_play.status, StatusCode::OK);
    let saga_play_json = saga_play.json();
    assert_eq!(saga_play_json["playMethod"], 0);
    let saga_audio_tracks = saga_play_json["audioTracks"]
        .as_array()
        .expect("audioTracks");
    assert_eq!(saga_audio_tracks.len(), 3);
    assert_eq!(saga_audio_tracks[0]["startOffset"], 0.0);
    assert_eq!(saga_audio_tracks[1]["startOffset"], 100.0);
    assert_eq!(saga_audio_tracks[2]["startOffset"], 220.0);
    assert_eq!(
        saga_audio_tracks[2]["contentUrl"],
        format!("/api/items/{}/file/2", fixture.saga_id)
    );

    // Range 206 直连播放与附件头（仅 basename，无绝对路径）。
    let ranged = abs_send_raw(
        &router,
        Method::GET,
        &format!("/api/items/{}/file/0", fixture.solo_id),
        &[
            ("authorization", &format!("Bearer {token}")),
            ("range", "bytes=0-7"),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&ranged.bytes, &fixture.solo_bytes[..8]);
    assert_eq!(
        ranged
            .headers
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        ranged
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("audio/mp4")
    );
    assert_eq!(
        ranged
            .headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 0-7/{}", fixture.solo_bytes.len()).as_str())
    );
    let disposition = ranged
        .headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .expect("content disposition");
    assert!(disposition.contains("Book.m4b"));
    assert!(!disposition.contains(&base_text));
    let track_two = abs_send(
        &router,
        Method::GET,
        &format!("/api/items/{}/file/1", fixture.saga_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(track_two.status, StatusCode::OK);
    assert_eq!(track_two.bytes, fixture.track_two_bytes);

    // 非法 ino / 不存在条目 / 非有声书条目 → 404。
    for path in [
        format!("/api/items/{}/file/1", fixture.solo_id),
        format!("/api/items/{}/file/abc", fixture.solo_id),
        format!("/api/items/{}/file/9", fixture.saga_id),
        format!("/api/items/{}/file/0", fixture.disabled_root),
        "/api/items/999999".to_owned(),
        "/api/items/999999/cover".to_owned(),
    ] {
        let response = abs_send(&router, Method::GET, &path, Some(&token), None).await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "expected 404 for {path}: {}",
            response.text()
        );
    }

    // stream_semaphore(1)：许可持有到响应体 drop。
    let limited_stream_state =
        omni_server::build_abs_state(&app.state).with_stream_semaphore(Arc::new(Semaphore::new(1)));
    let limited_stream_router = omni_audiobookshelf::build_abs_router(limited_stream_state);
    let first_request = protocol_request(
        Method::GET,
        &format!("/api/items/{}/file/0", fixture.solo_id),
        &[("authorization", &format!("Bearer {token}"))],
        Vec::new(),
    );
    let first = limited_stream_router
        .clone()
        .oneshot(first_request)
        .await
        .expect("first file response");
    assert_eq!(first.status(), StatusCode::OK);
    let second = abs_send(
        &limited_stream_router,
        Method::GET,
        &format!("/api/items/{}/file/0", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    drop(first);
    let third = abs_send(
        &limited_stream_router,
        Method::GET,
        &format!("/api/items/{}/file/0", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(third.status, StatusCode::OK);

    // file_read_semaphore(1)：封面许可持有到响应体 drop。
    let limited_read_state = omni_server::build_abs_state(&app.state)
        .with_file_read_semaphore(Arc::new(Semaphore::new(1)));
    let limited_read_router = omni_audiobookshelf::build_abs_router(limited_read_state);
    let first_cover_request = protocol_request(
        Method::GET,
        &format!("/api/items/{}/cover", fixture.solo_id),
        &[("authorization", &format!("Bearer {token}"))],
        Vec::new(),
    );
    let first_cover = limited_read_router
        .clone()
        .oneshot(first_cover_request)
        .await
        .expect("first cover response");
    assert_eq!(first_cover.status(), StatusCode::OK);
    let second_cover = abs_send(
        &limited_read_router,
        Method::GET,
        &format!("/api/items/{}/cover", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(second_cover.status, StatusCode::TOO_MANY_REQUESTS);
    drop(first_cover);
    let third_cover = abs_send(
        &limited_read_router,
        Method::GET,
        &format!("/api/items/{}/cover", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(third_cover.status, StatusCode::OK);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // 用 symlink 替换已索引音频文件：file 端点必须拒绝且不泄露外部内容。
        let outside = fixture.base.join("abs-outside-secret.bin");
        std::fs::write(&outside, b"ABS-TOP-SECRET-OUTSIDE").expect("write outside");
        let solo_path = fixture.books_dir.join("Author").join("Book.m4b");
        std::fs::remove_file(&solo_path).expect("remove solo file");
        symlink(&outside, &solo_path).expect("symlink solo file");
        let symlinked = abs_send(
            &router,
            Method::GET,
            &format!("/api/items/{}/file/0", fixture.solo_id),
            Some(&token),
            None,
        )
        .await;
        assert_ne!(symlinked.status, StatusCode::OK);
        assert!(!symlinked.text().contains("ABS-TOP-SECRET-OUTSIDE"));
        let symlinked_cover = abs_send(
            &router,
            Method::GET,
            &format!("/api/items/{}/cover", fixture.solo_id),
            Some(&token),
            None,
        )
        .await;
        assert_ne!(symlinked_cover.status, StatusCode::OK);
        assert!(!symlinked_cover.text().contains("ABS-TOP-SECRET-OUTSIDE"));
        std::fs::remove_file(&solo_path).expect("remove symlink");
        std::fs::write(&solo_path, &fixture.solo_bytes).expect("restore solo file");

        // 根目录整体被替换为 symlink：必须拒绝，不得服务外部同名布局文件。
        let real_root = fixture.base.join("books-real");
        std::fs::rename(&fixture.books_dir, &real_root).expect("rename real root");
        let outside_root = fixture.base.join("abs-outside-root");
        std::fs::create_dir_all(outside_root.join("Author")).expect("outside author dir");
        std::fs::write(
            outside_root.join("Author").join("Book.m4b"),
            b"ABS-ROOT-SWAP-SECRET",
        )
        .expect("write outside book");
        symlink(&outside_root, &fixture.books_dir).expect("root symlink swap");
        let swapped = abs_send(
            &router,
            Method::GET,
            &format!("/api/items/{}/file/0", fixture.solo_id),
            Some(&token),
            None,
        )
        .await;
        assert_ne_status_not_ok(&swapped, "ABS-ROOT-SWAP-SECRET");
        std::fs::remove_file(&fixture.books_dir).expect("remove root symlink");
        std::fs::rename(&real_root, &fixture.books_dir).expect("restore real root");
    }
}

fn assert_ne_status_not_ok(response: &HttpResponse, secret: &str) {
    assert_ne!(response.status, StatusCode::OK);
    assert!(!response.text().contains(secret));
}

#[tokio::test]
async fn progress_sync_items_in_progress_isolation_and_disabled_root() {
    let fixture = setup_fixture("p8b-abs-progress").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);
    let token = admin_token(&router).await;

    // 初始无进度 → 404。
    let initial = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(initial.status, StatusCode::NOT_FOUND);

    // PATCH 仅传 currentTime：duration 从条目推导，progress 按比例计算。
    let patched = abs_send(
        &router,
        Method::PATCH,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        Some(json!({"currentTime": 42.5})),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    let patched_json = patched.json();
    assert_eq!(patched_json["userId"], fixture.admin_id.to_string());
    assert_eq!(patched_json["libraryItemId"], fixture.solo_id.to_string());
    assert_eq!(patched_json["currentTime"], 42.5);
    assert_eq!(patched_json["duration"], 600.0);
    let expected_progress = 42.5 / 600.0;
    assert!(
        (patched_json["progress"].as_f64().expect("progress") - expected_progress).abs() < 1e-9
    );
    assert_eq!(patched_json["isFinished"], false);
    assert!(patched_json["lastUpdate"].as_i64().expect("lastUpdate") > 0);

    let fetched = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(fetched.status, StatusCode::OK);
    assert_eq!(fetched.json()["currentTime"], 42.5);

    // /api/me mediaProgress、items-in-progress 与 personalized 均反映进度。
    let me = abs_send(&router, Method::GET, "/api/me", Some(&token), None)
        .await
        .json();
    let media_progress = me["mediaProgress"].as_array().expect("mediaProgress");
    assert_eq!(media_progress.len(), 1);
    assert_eq!(
        media_progress[0]["libraryItemId"],
        fixture.solo_id.to_string()
    );
    let in_progress = abs_send(
        &router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(in_progress.status, StatusCode::OK);
    let in_progress_json = in_progress.json();
    let in_progress_results = in_progress_json["results"].as_array().expect("results");
    assert_eq!(in_progress_results.len(), 1);
    assert_eq!(in_progress_results[0]["id"], fixture.solo_id.to_string());
    assert_eq!(
        in_progress_results[0]["userMediaProgress"]["currentTime"],
        42.5
    );
    let personalized = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", fixture.root_id),
        Some(&token),
        None,
    )
    .await
    .json();
    let continuing = personalized["shelves"]
        .as_array()
        .expect("shelves")
        .iter()
        .find(|shelf| shelf["id"] == "continue-listening")
        .expect("continue shelf");
    let continuing_entities = continuing["entities"].as_array().expect("entities");
    assert_eq!(continuing_entities.len(), 1);
    assert_eq!(continuing_entities[0]["id"], fixture.solo_id.to_string());

    // play 会话带上续播位置。
    let play = abs_send(
        &router,
        Method::POST,
        &format!("/api/items/{}/play", fixture.solo_id),
        Some(&token),
        Some(json!({})),
    )
    .await
    .json();
    assert_eq!(play["currentTime"], 42.5);
    assert_eq!(play["duration"], 600.0);

    // 完成状态：items-in-progress 与 continue-listening 排除已听完条目。
    let finished = abs_send(
        &router,
        Method::PATCH,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        Some(json!({"currentTime": 600.0, "duration": 600.0, "progress": 1.0, "isFinished": true})),
    )
    .await;
    assert_eq!(finished.status, StatusCode::OK, "{}", finished.text());
    let finished_json = finished.json();
    assert_eq!(finished_json["isFinished"], true);
    assert_eq!(finished_json["progress"], 1.0);
    let after_finished = abs_send(
        &router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&token),
        None,
    )
    .await
    .json();
    assert!(
        after_finished["results"]
            .as_array()
            .expect("results")
            .is_empty(),
        "finished items must leave items-in-progress"
    );

    // 多文件父条目进度使用合成总时长。
    let saga_progress = abs_send(
        &router,
        Method::PATCH,
        &format!("/api/me/progress/{}", fixture.saga_id),
        Some(&token),
        Some(json!({"currentTime": 150.0})),
    )
    .await;
    assert_eq!(
        saga_progress.status,
        StatusCode::OK,
        "{}",
        saga_progress.text()
    );
    let saga_progress_json = saga_progress.json();
    assert_eq!(saga_progress_json["duration"], 300.0);
    assert_eq!(saga_progress_json["progress"], 0.5);

    // 非法进度输入 → 400；超大 body → 413。
    for bad_body in [
        json!({"currentTime": -1.0}),
        json!({"progress": 2.0}),
        json!({"duration": -5.0}),
    ] {
        let bad = abs_send(
            &router,
            Method::PATCH,
            &format!("/api/me/progress/{}", fixture.solo_id),
            Some(&token),
            Some(bad_body),
        )
        .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.text());
    }
    let huge = format!(
        "{{\"currentTime\":1.0,\"pad\":\"{}\"}}",
        "x".repeat(9 * 1024)
    );
    let oversized = abs_send_raw(
        &router,
        Method::PATCH,
        &format!("/api/me/progress/{}", fixture.solo_id),
        &[
            ("authorization", &format!("Bearer {token}")),
            ("content-type", "application/json"),
        ],
        huge.into_bytes(),
    )
    .await;
    assert_eq!(oversized.status, StatusCode::PAYLOAD_TOO_LARGE);

    // 非有声书条目（子 Audio）不允许写进度。
    let children = app
        .state
        .library
        .list_items(&omni_storage::LibraryItemFilter {
            parent_id: Some(fixture.saga_id),
            item_types: vec![LibraryItemType::Audio],
            ..Default::default()
        })
        .await
        .expect("children");
    let child_id = children[0].id;
    let child_progress = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{child_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(child_progress.status, StatusCode::NOT_FOUND);

    // 跨用户隔离：bob 的进度读写只影响 bob，看不到 admin 的进度。
    let bob_id = create_bob(app).await;
    let bob_login = login(&router, "bob-abs", BOB_PASSWORD).await;
    assert_eq!(bob_login.status, StatusCode::OK, "{}", bob_login.text());
    let bob_token = bob_login.json()["user"]["token"]
        .as_str()
        .expect("bob token")
        .to_owned();
    let bob_initial = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(bob_initial.status, StatusCode::NOT_FOUND);
    let bob_patch = abs_send(
        &router,
        Method::PATCH,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&bob_token),
        Some(json!({"currentTime": 10.0})),
    )
    .await;
    assert_eq!(bob_patch.status, StatusCode::OK, "{}", bob_patch.text());
    assert_eq!(bob_patch.json()["userId"], bob_id.to_string());
    let admin_still = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await
    .json();
    assert_eq!(admin_still["currentTime"], 600.0);
    assert_eq!(admin_still["isFinished"], true);
    let bob_me = abs_send(&router, Method::GET, "/api/me", Some(&bob_token), None)
        .await
        .json();
    let bob_progress = bob_me["mediaProgress"].as_array().expect("bob progress");
    assert_eq!(bob_progress.len(), 1);
    assert_eq!(bob_progress[0]["currentTime"], 10.0);
    let bob_in_progress = abs_send(
        &router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&bob_token),
        None,
    )
    .await
    .json();
    let bob_results = bob_in_progress["results"].as_array().expect("results");
    assert_eq!(bob_results.len(), 1);
    assert_eq!(bob_results[0]["userMediaProgress"]["currentTime"], 10.0);

    // DELETE 只删除当前用户进度。
    let deleted = abs_send(
        &router,
        Method::DELETE,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let after_delete = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(after_delete.status, StatusCode::NOT_FOUND);
    let bob_still = abs_send(
        &router,
        Method::GET,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(bob_still.status, StatusCode::OK);
    let delete_missing = abs_send(
        &router,
        Method::DELETE,
        &format!("/api/me/progress/{}", fixture.solo_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(delete_missing.status, StatusCode::NO_CONTENT);

    // 禁用根目录后所有 ABS 端点返回 404 / 列表过滤。
    let disable = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/roots/{}", fixture.root_id),
            Auth::Bearer(&fixture.session.access_token),
            Some(&json!({"enabled": false})),
        )
        .await;
    assert_eq!(disable.status, StatusCode::OK, "{}", disable.text());
    for (method, path, body) in [
        (Method::GET, format!("/api/items/{}", fixture.solo_id), None),
        (
            Method::GET,
            format!("/api/items/{}/cover", fixture.solo_id),
            None,
        ),
        (
            Method::GET,
            format!("/api/items/{}/file/0", fixture.solo_id),
            None,
        ),
        (
            Method::POST,
            format!("/api/items/{}/play", fixture.solo_id),
            Some(json!({})),
        ),
        (
            Method::GET,
            format!("/api/me/progress/{}", fixture.solo_id),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/me/progress/{}", fixture.solo_id),
            Some(json!({"currentTime": 1.0})),
        ),
    ] {
        let response = abs_send(&router, method, &path, Some(&token), body).await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "disabled root must yield 404 for {path}: {}",
            response.text()
        );
    }
    let libraries_after = abs_send(&router, Method::GET, "/api/libraries", Some(&token), None)
        .await
        .json();
    assert!(
        libraries_after["libraries"]
            .as_array()
            .expect("libraries")
            .is_empty()
    );
    let in_progress_after = abs_send(
        &router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&token),
        None,
    )
    .await
    .json();
    assert!(
        in_progress_after["results"]
            .as_array()
            .expect("results")
            .is_empty()
    );
    let _ = fixture.admin_id;
    let _ = fixture.saga_id;
    let _ = fixture.track_one_bytes;
    let _ = fixture.track_three_bytes;
    let _ = fixture.root_id;
}

/// 直接向存储层写入一本有声书及其进度（绕过 HTTP/扫描，用于批量构造 >500 条进度的回归夹具）。
async fn seed_progress_book(
    app: &TestApp,
    user_id: i64,
    root_id: i64,
    title: &str,
    current_time_secs: f64,
    is_finished: bool,
    last_update_ms: i64,
) -> i64 {
    let item = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::Audiobook,
            title,
            format!("/library/seed-{root_id}/{title}.m4b"),
        ))
        .await
        .expect("seed audiobook item");
    app.state
        .audiobook_progress
        .upsert(&AudiobookProgress {
            user_id,
            item_id: item.id,
            current_time_secs,
            duration_secs: 600.0,
            progress: if is_finished {
                1.0
            } else {
                current_time_secs / 600.0
            },
            is_finished,
            last_update_ms,
        })
        .await
        .expect("seed audiobook progress");
    item.id
}

/// 提取 personalized 响应中 Continue Listening 书架的实体 ID（保持响应顺序）。
fn continue_listening_ids(personalized: &Value) -> Vec<String> {
    personalized["shelves"]
        .as_array()
        .expect("shelves")
        .iter()
        .find(|shelf| shelf["id"] == "continue-listening")
        .expect("continue-listening shelf")["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .map(|entity| entity["id"].as_str().expect("entity id").to_owned())
        .collect()
}

#[tokio::test]
async fn continue_listening_survives_510_newer_finished_audiobooks() {
    let fixture = setup_fixture("p8b-abs-continue-finished").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);
    let token = admin_token(&router).await;

    // 回归 1：1 本较旧的未完成有声书 + 510 本更新的已听完有声书（同一启用库）。
    let old_unfinished = seed_progress_book(
        app,
        fixture.admin_id,
        fixture.root_id,
        "Old Unfinished",
        30.0,
        false,
        1_000,
    )
    .await;
    for index in 0..510 {
        seed_progress_book(
            app,
            fixture.admin_id,
            fixture.root_id,
            &format!("Newer Finished {index}"),
            600.0,
            true,
            10_000 + index,
        )
        .await;
    }

    let in_progress = abs_send(
        &router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(in_progress.status, StatusCode::OK, "{}", in_progress.text());
    let in_progress_json = in_progress.json();
    let results = in_progress_json["results"].as_array().expect("results");
    assert_eq!(
        results.len(),
        1,
        "510 newer finished rows must not crowd out the older unfinished audiobook"
    );
    assert_eq!(results[0]["id"], old_unfinished.to_string());
    assert_eq!(results[0]["userMediaProgress"]["currentTime"], 30.0);

    let personalized = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", fixture.root_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        personalized.status,
        StatusCode::OK,
        "{}",
        personalized.text()
    );
    assert_eq!(
        continue_listening_ids(&personalized.json()),
        vec![old_unfinished.to_string()],
        "Continue Listening must still return the older unfinished audiobook"
    );
}

#[tokio::test]
async fn continue_listening_survives_510_newer_unfinished_books_in_another_library() {
    let fixture = setup_fixture("p8b-abs-continue-root").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);
    let token = admin_token(&router).await;

    let root_b = app
        .state
        .library
        .create_root(&NewLibraryRoot {
            name: "Library B".to_owned(),
            kind: LibraryRootKind::Audiobooks,
            path: fixture.base.join("books-b").to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("create library B root");

    // 回归 2：1 本较旧的未完成有声书在 Library A + 510 本更新的未完成有声书在 Library B。
    let old_library_a = seed_progress_book(
        app,
        fixture.admin_id,
        fixture.root_id,
        "Older In Library A",
        30.0,
        false,
        1_000,
    )
    .await;
    let mut newest_b = 0;
    for index in 0..510 {
        newest_b = seed_progress_book(
            app,
            fixture.admin_id,
            root_b.id,
            &format!("Newer In Library B {index}"),
            20.0,
            false,
            10_000 + index,
        )
        .await;
    }

    let personalized_a = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", fixture.root_id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        personalized_a.status,
        StatusCode::OK,
        "{}",
        personalized_a.text()
    );
    assert_eq!(
        continue_listening_ids(&personalized_a.json()),
        vec![old_library_a.to_string()],
        "root-scoped filter must run before ORDER BY/LIMIT so Library A keeps its book"
    );

    // Library B 的 Continue Listening 仍按 lastUpdate 倒序最多返回 50 条。
    let personalized_b = abs_send(
        &router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", root_b.id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        personalized_b.status,
        StatusCode::OK,
        "{}",
        personalized_b.text()
    );
    let ids_b = continue_listening_ids(&personalized_b.json());
    assert_eq!(ids_b.len(), 50);
    assert!(ids_b.iter().all(|id| *id != old_library_a.to_string()));
    assert_eq!(ids_b[0], newest_b.to_string());

    // 跨库 items-in-progress 同样被 LIMIT 50 截断为最新的 50 条（均来自 Library B）。
    let in_progress = abs_send(
        &router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&token),
        None,
    )
    .await
    .json();
    let results = in_progress["results"].as_array().expect("results");
    assert_eq!(results.len(), 50);
    assert_eq!(results[0]["id"], newest_b.to_string());
    assert_eq!(in_progress["total"], 50);
}

#[tokio::test]
async fn media_progress_summaries_filter_to_enabled_audiobook_roots_before_limit() {
    let fixture = setup_fixture("p8b-abs-progress-visible").await;
    let app = &fixture.app;
    let router = omni_server::build_abs_app(&app.state);
    let token = admin_token(&router).await;

    // 1 条较旧的可见进度 + 510 条更新的禁用根目录进度。
    let old_visible = seed_progress_book(
        app,
        fixture.admin_id,
        fixture.root_id,
        "Old Visible Progress",
        30.0,
        false,
        1_000,
    )
    .await;
    for index in 0..510 {
        seed_progress_book(
            app,
            fixture.admin_id,
            fixture.disabled_root,
            &format!("Newer Hidden Progress {index}"),
            10.0,
            false,
            10_000 + index,
        )
        .await;
    }

    // /api/me：可见的旧进度必须保留，禁用根目录的新近进度不能挤占 500 行限额。
    let me = abs_send(&router, Method::GET, "/api/me", Some(&token), None).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.text());
    let me_json = me.json();
    let media_progress = me_json["mediaProgress"].as_array().expect("mediaProgress");
    assert_eq!(media_progress.len(), 1);
    assert_eq!(media_progress[0]["libraryItemId"], old_visible.to_string());
    assert_eq!(
        me_json["user"]["mediaProgress"]
            .as_array()
            .expect("user mediaProgress")
            .len(),
        1
    );

    // /login 与 /api/authorize 内嵌的 user.mediaProgress 同样保留旧可见进度。
    let login_response = login(&router, "admin", ADMIN_PASSWORD).await;
    assert_eq!(
        login_response.status,
        StatusCode::OK,
        "{}",
        login_response.text()
    );
    let login_json = login_response.json();
    let login_progress = login_json["user"]["mediaProgress"]
        .as_array()
        .expect("login mediaProgress");
    assert_eq!(login_progress.len(), 1);
    assert_eq!(login_progress[0]["libraryItemId"], old_visible.to_string());

    let authorize = abs_send(&router, Method::POST, "/api/authorize", Some(&token), None).await;
    assert_eq!(authorize.status, StatusCode::OK, "{}", authorize.text());
    let authorize_json = authorize.json();
    let authorize_progress = authorize_json["user"]["mediaProgress"]
        .as_array()
        .expect("authorize mediaProgress");
    assert_eq!(authorize_progress.len(), 1);
    assert_eq!(
        authorize_progress[0]["libraryItemId"],
        old_visible.to_string()
    );
}
