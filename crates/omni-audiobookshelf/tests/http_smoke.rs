//! 端到端冒烟测试：真实 SQLite + 路由 + 测试夹具音频/封面文件。
//!
//! 覆盖登录/登出/鉴权回退、媒体库/条目/搜索/个性化、Direct Play 播放会话、
//! Range 直连、封面 ETag/304 与进度读写。测试只使用公开 API，不依赖 `omni-server`。

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use omni_audiobookshelf::{AbsState, build_abs_router};
use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_emby::cover_etag;
use omni_emby::{EmbyAuth, EmbyError};
use omni_storage::vault::CredentialVault;
use omni_storage::{
    AbsSessionRepo, AudiobookProgress, AudiobookProgressRepo, Chapter, Database, LibraryItemType,
    LibraryRepo, LibraryRootKind, LibraryRootPatch, MediaStream, MediaStreamType, NewLibraryItem,
    NewLibraryRoot, NewUser, UserPatch, UserRepo,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

const CORRECT_PASSWORD: &str = "correct horse battery staple";
const STORED_HASH: &str = "stored-hash";
const USERNAME: &str = "alice";

struct FakeAuth;

impl EmbyAuth for FakeAuth {
    fn verify_password<'a>(
        &'a self,
        pw: String,
        encoded_hash: String,
    ) -> Pin<Box<dyn Future<Output = Result<bool, EmbyError>> + Send + 'a>> {
        Box::pin(async move { Ok(pw == CORRECT_PASSWORD && encoded_hash == STORED_HASH) })
    }

    fn dummy_verify<'a>(
        &'a self,
        _pw: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbyError>> + Send + 'a>> {
        Box::pin(async move { Ok(()) })
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omni-abs-smoke-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Harness {
    router: Router,
    state: AbsState,
    _dir: TempDir,
    user_id: i64,
    root_id: i64,
    single_id: i64,
    multi_id: i64,
    books_dir: PathBuf,
}

fn write_bytes(path: &std::path::Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, bytes).expect("fixture file");
}

async fn harness() -> Harness {
    harness_with_auth(Arc::new(FakeAuth)).await
}

async fn harness_with_auth(auth: Arc<dyn EmbyAuth>) -> Harness {
    harness_with_options(auth, TrustedProxies::empty(), Duration::from_secs(90)).await
}

async fn harness_with_options(
    auth: Arc<dyn EmbyAuth>,
    trusted_proxies: TrustedProxies,
    playback_ttl: Duration,
) -> Harness {
    let dir = TempDir::new("http");
    let db_path = dir.path.join("test.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database init");
    let pool = database.pool().clone();
    let vault = CredentialVault::from_master_key(&[7_u8; 32]).expect("vault key");
    let users = UserRepo::new(pool.clone(), vault);
    let library = LibraryRepo::new(pool.clone());
    let sessions = AbsSessionRepo::new(pool.clone());
    let progress = AudiobookProgressRepo::new(pool.clone());

    let user = users
        .create(&NewUser {
            name: USERNAME.to_owned(),
            email: None,
            hashed_password: Some(STORED_HASH.to_owned()),
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("user creates");

    let books_dir = dir.path.join("books");
    std::fs::create_dir_all(&books_dir).expect("books dir");
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Audiobooks".to_owned(),
            kind: LibraryRootKind::Audiobooks,
            path: books_dir.to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root creates");

    // 单文件书：1000 字节可预测内容 + 两章（第二章缺 end_ticks）。
    let single_path = books_dir.join("Author").join("Book.m4b");
    let single_bytes: Vec<u8> = (0..1000_u32).map(|value| (value % 251) as u8).collect();
    write_bytes(&single_path, &single_bytes);
    let mut single = NewLibraryItem::new(
        root.id,
        LibraryItemType::Audiobook,
        "The Book",
        single_path.to_string_lossy().into_owned(),
    );
    single.container = Some("m4b".to_owned());
    single.file_size = Some(single_bytes.len() as i64);
    single.duration_ticks = Some(600_000_000);
    single.media_streams = vec![MediaStream::new(0, MediaStreamType::Audio, "aac")];
    single.chapters = vec![
        Chapter {
            start_ticks: 0,
            end_ticks: Some(100_000_000),
            title: "One".to_owned(),
        },
        Chapter {
            start_ticks: 100_000_000,
            end_ticks: None,
            title: "Two".to_owned(),
        },
    ];
    single.artist = Some("Artist".to_owned());
    single.album_artist = Some("Author".to_owned());
    single.narrator = Some("Narrator".to_owned());
    single.overview = Some("An overview".to_owned());
    single.year = Some(2020);
    single.genre = Some("Fantasy, Adventure".to_owned());
    single.bitrate_kbps = Some(128);
    let single = library.upsert_item(&single).await.expect("single upsert");

    // 多文件书：目录 + 两个 Audio 子条目 + folder 封面。
    let saga_dir = books_dir.join("Saga");
    std::fs::create_dir_all(&saga_dir).expect("saga dir");
    let track_one: Vec<u8> = vec![0xAA; 300];
    let track_two: Vec<u8> = vec![0xBB; 700];
    write_bytes(&saga_dir.join("01.mp3"), &track_one);
    write_bytes(&saga_dir.join("02.mp3"), &track_two);
    let jpeg: Vec<u8> = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
    ];
    write_bytes(&saga_dir.join("cover.jpg"), &jpeg);

    let mut multi = NewLibraryItem::new(
        root.id,
        LibraryItemType::Audiobook,
        "Saga",
        saga_dir.to_string_lossy().into_owned(),
    );
    multi.duration_ticks = Some(300_000_000);
    let multi = library.upsert_item(&multi).await.expect("multi upsert");

    let mut first = NewLibraryItem::new(
        root.id,
        LibraryItemType::Audio,
        "Part One",
        saga_dir.join("01.mp3").to_string_lossy().into_owned(),
    );
    first.parent_id = Some(multi.id);
    first.season_number = Some(1);
    first.episode_number = Some(1);
    first.container = Some("mp3".to_owned());
    first.file_size = Some(track_one.len() as i64);
    first.duration_ticks = Some(100_000_000);
    let _ = library.upsert_item(&first).await.expect("child one");

    let mut second = NewLibraryItem::new(
        root.id,
        LibraryItemType::Audio,
        "Part Two",
        saga_dir.join("02.mp3").to_string_lossy().into_owned(),
    );
    second.parent_id = Some(multi.id);
    second.season_number = Some(1);
    second.episode_number = Some(2);
    second.container = Some("mp3".to_owned());
    second.file_size = Some(track_two.len() as i64);
    second.duration_ticks = Some(200_000_000);
    let _ = library.upsert_item(&second).await.expect("child two");

    let state = AbsState::new(users, library, sessions, progress, auth)
        .with_trusted_proxies(trusted_proxies)
        .with_playback_sessions(PlaybackSessionTracker::with_limits(playback_ttl, 64));
    let router = build_abs_router(state.clone());
    Harness {
        router,
        state,
        _dir: dir,
        user_id: user.id,
        root_id: root.id,
        single_id: single.id,
        multi_id: multi.id,
        books_dir: books_dir.clone(),
    }
}

struct HttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).expect("json body")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

async fn send_raw(
    router: &Router,
    method: Method,
    uri: &str,
    authorization: Option<&str>,
    body: Option<Vec<u8>>,
) -> HttpResponse {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = authorization {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    let body = match body {
        Some(bytes) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request builds");
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads")
        .to_vec();
    HttpResponse {
        status,
        headers,
        bytes,
    }
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    authorization: Option<&str>,
    body: Option<Value>,
) -> HttpResponse {
    send_raw(
        router,
        method,
        uri,
        authorization,
        body.map(|value| value.to_string().into_bytes()),
    )
    .await
}

async fn login(router: &Router, username: &str, pw: &str) -> HttpResponse {
    send(
        router,
        Method::POST,
        "/login",
        None,
        Some(json!({"username": username, "password": pw})),
    )
    .await
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn abs_http_smoke() {
    let h = harness().await;
    let router = &h.router;

    // ---- 公共状态 ----
    let status = send(router, Method::GET, "/status", None, None).await;
    assert_eq!(status.status, StatusCode::OK);
    let body = status.json();
    assert_eq!(body["app"], "OmniPilot");
    assert_eq!(body["isInit"], true);
    assert_eq!(body["language"], "zh-cn");
    assert!(body["serverVersion"].is_string());
    assert!(!status.text().contains("/books"));

    // 未知路径 404；无令牌 401。
    assert_eq!(
        send(router, Method::GET, "/api/nope", None, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(router, Method::GET, "/api/me", None, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // ---- 登录：未知字段 400、错误口令 401、成功 200 ----
    let unknown_field = send(
        router,
        Method::POST,
        "/login",
        None,
        Some(json!({"username": USERNAME, "password": CORRECT_PASSWORD, "extra": 1})),
    )
    .await;
    assert_eq!(unknown_field.status, StatusCode::BAD_REQUEST);
    let bad = login(router, USERNAME, "wrong").await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    assert!(bad.json()["error"].is_string());
    assert!(!bad.text().contains("wrong"));
    let bad_user = login(router, "nobody", "wrong").await;
    assert_eq!(bad_user.status, StatusCode::UNAUTHORIZED);

    let ok = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(
        ok.headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = ok.json();
    assert_eq!(body["user"]["id"], h.user_id.to_string());
    assert_eq!(body["user"]["username"], USERNAME);
    assert_eq!(body["user"]["type"], "user");
    assert_eq!(body["user"]["isActive"], true);
    assert_eq!(body["user"]["permissions"]["download"], true);
    assert_eq!(body["user"]["permissions"]["update"], false);
    assert_eq!(body["user"]["permissions"]["upload"], false);
    assert_eq!(body["user"]["mediaProgress"], json!([]));
    assert_eq!(body["userDefaultLibraryId"], h.root_id.to_string());
    assert_eq!(body["serverSettings"]["id"], "omnipilot");
    assert_eq!(body["serverSettings"]["language"], "zh-cn");
    let token = body["user"]["token"].as_str().expect("token").to_owned();
    assert!(token.len() > 20);
    let auth = bearer(&token);

    // ---- authorize / me ----
    let authorize = send(router, Method::POST, "/api/authorize", Some(&auth), None).await;
    assert_eq!(authorize.status, StatusCode::OK);
    assert_eq!(
        authorize
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = authorize.json();
    assert_eq!(body["user"]["username"], USERNAME);
    assert_eq!(body["user"]["token"], Value::Null);
    assert_eq!(body["userDefaultLibraryId"], h.root_id.to_string());
    assert_eq!(body["serverSettings"]["id"], "omnipilot");

    let me = send(router, Method::GET, "/api/me", Some(&auth), None).await;
    assert_eq!(me.status, StatusCode::OK);
    let body = me.json();
    assert_eq!(body["user"]["username"], USERNAME);
    assert_eq!(body["user"]["token"], Value::Null);
    assert_eq!(body["mediaProgress"], json!([]));

    // ?token= 对非媒体端点无效。
    let query_only = send(
        router,
        Method::GET,
        &format!("/api/me?token={token}"),
        None,
        None,
    )
    .await;
    assert_eq!(query_only.status, StatusCode::UNAUTHORIZED);
    // 无效 Bearer 即使带合法 ?token 也必须 401。
    let invalid_header = send(
        router,
        Method::GET,
        &format!("/api/me?token={token}"),
        Some("Bearer not-a-token"),
        None,
    )
    .await;
    assert_eq!(invalid_header.status, StatusCode::UNAUTHORIZED);

    // ---- 媒体库 ----
    let libraries = send(router, Method::GET, "/api/libraries", Some(&auth), None).await;
    assert_eq!(libraries.status, StatusCode::OK);
    let body = libraries.json();
    assert_eq!(body["libraries"].as_array().map(Vec::len), Some(1));
    let library = &body["libraries"][0];
    assert_eq!(library["id"], h.root_id.to_string());
    assert_eq!(library["name"], "Audiobooks");
    assert_eq!(library["displayName"], "Audiobooks");
    assert_eq!(library["mediaType"], "book");
    assert_eq!(library["provider"], "local");
    assert_eq!(library["icon"], "audiobookshelf");
    assert_eq!(library["folders"], json!([]));
    assert!(!libraries.text().contains("/books"));

    let single_lib = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(single_lib.status, StatusCode::OK);
    assert_eq!(single_lib.json()["name"], "Audiobooks");
    assert_eq!(
        send(
            router,
            Method::GET,
            "/api/libraries/9999",
            Some(&auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // ---- 条目列表 ----
    let items = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/items", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(items.status, StatusCode::OK);
    let body = items.json();
    assert_eq!(body["total"], 2);
    assert_eq!(body["page"], 0);
    assert_eq!(body["limit"], 50);
    let results = body["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    for entry in results {
        assert_eq!(entry["mediaType"], "book");
        assert_eq!(entry["libraryId"], h.root_id.to_string());
        let path = entry["path"].as_str().expect("path");
        assert!(!path.starts_with('/'));
        assert!(!entry.to_string().contains("/books"));
    }
    let single_entry = results
        .iter()
        .find(|entry| entry["id"].as_str() == Some(h.single_id.to_string().as_str()))
        .expect("single in list");
    assert_eq!(single_entry["media"]["metadata"]["title"], "The Book");
    assert_eq!(single_entry["media"]["metadata"]["author"], "Author");
    assert_eq!(single_entry["media"]["metadata"]["narrator"], "Narrator");
    assert_eq!(
        single_entry["media"]["metadata"]["description"],
        "An overview"
    );
    assert_eq!(single_entry["media"]["metadata"]["publishedYear"], 2020);
    assert_eq!(single_entry["media"]["duration"], 60.0);
    assert_eq!(single_entry["media"]["numTracks"], 1);
    assert_eq!(single_entry["media"]["numChapters"], 2);
    let multi_entry = results
        .iter()
        .find(|entry| entry["id"].as_str() == Some(h.multi_id.to_string().as_str()))
        .expect("multi in list");
    assert_eq!(multi_entry["media"]["numTracks"], 2);
    assert_eq!(multi_entry["media"]["duration"], 30.0);
    assert_eq!(multi_entry["path"], "Saga");

    // 分页钳制：limit=999 -> 200；page 超界 -> 空结果。
    let clamped = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/items?limit=999", h.root_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(clamped["limit"], 200);
    let empty_page = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/items?page=5&limit=50", h.root_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(empty_page["results"], json!([]));
    assert_eq!(empty_page["total"], 2);

    // ---- 搜索 ----
    for needle in ["the", "AUTHOR", "narr"] {
        let search = send(
            router,
            Method::GET,
            &format!("/api/libraries/{}/search?q={needle}", h.root_id),
            Some(&auth),
            None,
        )
        .await;
        assert_eq!(search.status, StatusCode::OK);
        let body = search.json();
        assert_eq!(body["book"].as_array().map(Vec::len), Some(1), "q={needle}");
        assert_eq!(body["book"][0]["id"], h.single_id.to_string());
        assert_eq!(body["authors"], json!([]));
        assert_eq!(body["series"], json!([]));
        assert_eq!(body["tags"], json!([]));
        assert_eq!(body["genres"], json!([]));
        assert_eq!(body["narrators"], json!([]));
    }
    let no_match = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=zzzz", h.root_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(no_match["book"], json!([]));

    // ---- 条目详情（单文件） ----
    let detail = send(
        router,
        Method::GET,
        &format!("/api/items/{}", h.single_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(detail.status, StatusCode::OK);
    let body = detail.json();
    assert_eq!(body["id"], h.single_id.to_string());
    assert_eq!(body["libraryId"], h.root_id.to_string());
    assert_eq!(body["mediaType"], "book");
    assert_eq!(body["path"], "Author/Book.m4b");
    assert!(body.get("userMediaProgress").is_none());
    assert!(!detail.text().contains("/books"));
    let media = &body["media"];
    assert_eq!(media["metadata"]["title"], "The Book");
    assert_eq!(media["metadata"]["genres"], json!(["Fantasy", "Adventure"]));
    assert_eq!(media["duration"], 60.0);
    assert_eq!(media["numTracks"], 1);
    assert_eq!(media["numChapters"], 2);
    assert_eq!(media["chapters"][0]["id"], 0);
    assert_eq!(media["chapters"][0]["start"], 0.0);
    assert_eq!(media["chapters"][0]["end"], 10.0);
    assert_eq!(media["chapters"][1]["start"], 10.0);
    assert_eq!(media["chapters"][1]["end"], 60.0);
    assert_eq!(media["audioFiles"][0]["ino"], 0);
    assert_eq!(media["audioFiles"][0]["filename"], "Book.m4b");
    assert_eq!(media["audioFiles"][0]["ext"], "m4b");
    assert_eq!(media["audioFiles"][0]["duration"], 60.0);
    assert_eq!(media["audioFiles"][0]["size"], 1000);
    assert_eq!(media["audioFiles"][0]["codec"], "aac");
    assert_eq!(media["audioFiles"][0]["bitRate"], 128000);
    assert!(media["audioFiles"][0]["mimeType"].is_string());
    assert_eq!(media["tracks"][0]["index"], 0);
    assert_eq!(media["tracks"][0]["start"], 0.0);
    assert_eq!(media["tracks"][0]["title"], "The Book");
    assert_eq!(
        media["tracks"][0]["contentUrl"],
        format!("/api/items/{}/file/0", h.single_id)
    );

    let detail_progress = send(
        router,
        Method::GET,
        &format!("/api/items/{}?include=progress", h.single_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(detail_progress["userMediaProgress"], Value::Null);

    // ---- 条目详情（多文件） ----
    let multi_detail = send(
        router,
        Method::GET,
        &format!("/api/items/{}", h.multi_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(multi_detail["path"], "Saga");
    assert_eq!(multi_detail["media"]["numTracks"], 2);
    assert_eq!(
        multi_detail["media"]["audioFiles"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(multi_detail["media"]["audioFiles"][0]["filename"], "01.mp3");
    assert_eq!(multi_detail["media"]["audioFiles"][1]["ino"], 1);
    assert_eq!(multi_detail["media"]["audioFiles"][1]["filename"], "02.mp3");
    assert_eq!(multi_detail["media"]["audioFiles"][1]["ext"], "mp3");
    assert_eq!(multi_detail["media"]["audioFiles"][1]["duration"], 20.0);
    assert_eq!(multi_detail["media"]["tracks"][0]["start"], 0.0);
    assert_eq!(multi_detail["media"]["tracks"][1]["start"], 10.0);
    assert_eq!(multi_detail["media"]["tracks"][1]["title"], "Part Two");
    assert_eq!(
        multi_detail["media"]["tracks"][1]["contentUrl"],
        format!("/api/items/{}/file/1", h.multi_id)
    );

    // 非 Audiobook 子条目 id 直接访问必须 404。
    let child_id = h
        .state
        .library
        .list_items(&omni_storage::LibraryItemFilter {
            root_ids: Some(vec![h.root_id]),
            parent_id: Some(h.multi_id),
            item_types: vec![LibraryItemType::Audio],
            ..Default::default()
        })
        .await
        .expect("children list")[0]
        .id;
    assert_eq!(
        send(
            router,
            Method::GET,
            &format!("/api/items/{child_id}"),
            Some(&auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // ---- 直连音频（Range + Content-Disposition + 查询令牌回退） ----
    let file = send(
        router,
        Method::GET,
        &format!("/api/items/{}/file/0", h.single_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(file.status, StatusCode::OK);
    assert_eq!(file.bytes.len(), 1000);
    assert_eq!(
        file.headers
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        file.headers
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("inline; filename=\"Book.m4b\"")
    );
    assert!(file.headers.get(header::CONTENT_TYPE).is_some());

    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/items/{}/file/0", h.single_id))
        .header(header::AUTHORIZATION, auth.as_str())
        .header(header::RANGE, "bytes=10-19")
        .body(Body::empty())
        .expect("range request");
    let ranged = router
        .clone()
        .oneshot(request)
        .await
        .expect("range response");
    assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        ranged
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some("bytes 10-19/1000")
    );
    let ranged_body = axum::body::to_bytes(ranged.into_body(), usize::MAX)
        .await
        .expect("range body");
    assert_eq!(ranged_body.as_ref(), &file.bytes[10..20]);

    // ?token= 回退只对 cover/file 生效。
    let via_query = send(
        router,
        Method::GET,
        &format!("/api/items/{}/file/0?token={token}", h.single_id),
        None,
        None,
    )
    .await;
    assert_eq!(via_query.status, StatusCode::OK);
    assert_eq!(via_query.bytes.len(), 1000);
    // 无效 Authorization 头优先，绝不回退查询令牌。
    let invalid_with_query = send(
        router,
        Method::GET,
        &format!("/api/items/{}/file/0?token={token}", h.single_id),
        Some("Bearer nope"),
        None,
    )
    .await;
    assert_eq!(invalid_with_query.status, StatusCode::UNAUTHORIZED);
    // 重复 token 参数 fail closed。
    let duplicate = send(
        router,
        Method::GET,
        &format!(
            "/api/items/{}/file/0?token={token}&token={token}",
            h.single_id
        ),
        None,
        None,
    )
    .await;
    assert_eq!(duplicate.status, StatusCode::UNAUTHORIZED);
    // 单文件只有 ino 0；非法 ino / 越界 ino 都 404。
    for bad_ino in ["1", "abc", "-1"] {
        let response = send(
            router,
            Method::GET,
            &format!("/api/items/{}/file/{bad_ino}", h.single_id),
            Some(&auth),
            None,
        )
        .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "ino={bad_ino}");
    }
    // 多文件第二个音轨。
    let second_track = send(
        router,
        Method::GET,
        &format!("/api/items/{}/file/1", h.multi_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(second_track.status, StatusCode::OK);
    assert_eq!(second_track.bytes, vec![0xBB; 700]);
    assert_eq!(
        second_track
            .headers
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("inline; filename=\"02.mp3\"")
    );

    // ---- 封面：folder cover.jpg + ETag + If-None-Match 304 ----
    let cover = send(
        router,
        Method::GET,
        &format!("/api/items/{}/cover", h.multi_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(cover.status, StatusCode::OK);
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
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert_eq!(cover.bytes.len(), 22);
    let not_modified = send_raw(
        router,
        Method::GET,
        &format!("/api/items/{}/cover?token={token}", h.multi_id),
        None,
        None,
    )
    .await;
    assert_eq!(not_modified.status, StatusCode::OK);
    let conditional = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/items/{}/cover", h.multi_id))
                .header(header::AUTHORIZATION, auth.as_str())
                .header(header::IF_NONE_MATCH, etag.as_str())
                .body(Body::empty())
                .expect("conditional request"),
        )
        .await
        .expect("conditional response");
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
    assert!(conditional.headers().get(header::ETAG).is_some());
    assert_eq!(
        conditional
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("private, max-age=3600")
    );
    let conditional_body = axum::body::to_bytes(conditional.into_body(), usize::MAX)
        .await
        .expect("304 body");
    assert!(conditional_body.is_empty());
    // 没有封面的单文件书 -> 404。
    assert_eq!(
        send(
            router,
            Method::GET,
            &format!("/api/items/{}/cover", h.single_id),
            Some(&auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    // 查询令牌也允许访问封面。
    let cover_query = send(
        router,
        Method::GET,
        &format!("/api/items/{}/cover?token={token}", h.multi_id),
        None,
        None,
    )
    .await;
    assert_eq!(cover_query.status, StatusCode::OK);

    // ---- 播放会话（Direct Play, playMethod=0） ----
    let play = send(
        router,
        Method::POST,
        &format!("/api/items/{}/play", h.multi_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(play.status, StatusCode::OK);
    let body = play.json();
    assert_eq!(body["id"], h.multi_id.to_string());
    assert_eq!(body["userId"], h.user_id.to_string());
    assert_eq!(body["libraryItemId"], h.multi_id.to_string());
    assert_eq!(body["episodeId"], Value::Null);
    assert_eq!(body["mediaType"], "book");
    assert_eq!(body["playMethod"], 0);
    assert_eq!(body["currentTime"], 0.0);
    assert_eq!(body["duration"], 30.0);
    assert_eq!(body["mediaMetadata"]["title"], "Saga");
    assert_eq!(body["chapters"].as_array().map(Vec::len), Some(0));
    let tracks = body["audioTracks"].as_array().expect("audioTracks");
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0]["index"], 0);
    assert_eq!(tracks[0]["startOffset"], 0.0);
    assert_eq!(tracks[0]["title"], "Part One");
    assert_eq!(tracks[1]["index"], 1);
    assert_eq!(tracks[1]["startOffset"], 10.0);
    assert_eq!(tracks[1]["duration"], 20.0);
    assert_eq!(
        tracks[1]["contentUrl"],
        format!("/api/items/{}/file/1", h.multi_id)
    );
    assert_eq!(tracks[1]["mimeType"], "audio/mpeg");
    assert_eq!(body["tracks"], body["audioTracks"]);
    let bad_play = send_raw(
        router,
        Method::POST,
        &format!("/api/items/{}/play", h.multi_id),
        Some(&auth),
        Some(b"not json".to_vec()),
    )
    .await;
    assert_eq!(bad_play.status, StatusCode::BAD_REQUEST);

    // ---- 进度读写 ----
    assert_eq!(
        send(
            router,
            Method::GET,
            &format!("/api/me/progress/{}", h.single_id),
            Some(&auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    let patched = send(
        router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(json!({"currentTime": 30})),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK);
    let body = patched.json();
    assert_eq!(body["id"], h.single_id.to_string());
    assert_eq!(body["userId"], h.user_id.to_string());
    assert_eq!(body["libraryItemId"], h.single_id.to_string());
    assert_eq!(body["episodeId"], Value::Null);
    assert_eq!(body["mediaItemId"], h.single_id.to_string());
    assert_eq!(body["mediaItemType"], "book");
    assert_eq!(body["currentTime"], 30.0);
    assert_eq!(body["duration"], 60.0);
    assert_eq!(body["progress"], 0.5);
    assert_eq!(body["isFinished"], false);
    assert!(body["lastUpdate"].as_i64().unwrap_or(0) > 1_600_000_000_000);
    let single_last_update = body["lastUpdate"].as_i64().unwrap_or(0);

    for invalid in [
        json!({"progress": 1.5}),
        json!({"progress": -0.1}),
        json!({"currentTime": -5}),
        json!({"duration": -1}),
        json!({"lastUpdate": -1}),
    ] {
        let response = send(
            router,
            Method::PATCH,
            &format!("/api/me/progress/{}", h.single_id),
            Some(&auth),
            Some(invalid.clone()),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "body={invalid}");
    }
    let oversized = send_raw(
        router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(vec![b' '; 9 * 1024]),
    )
    .await;
    assert_eq!(oversized.status, StatusCode::PAYLOAD_TOO_LARGE);
    // 非 Audiobook 条目 / 未知条目 404。
    assert_eq!(
        send(
            router,
            Method::PATCH,
            &format!("/api/me/progress/{child_id}"),
            Some(&auth),
            Some(json!({"currentTime": 1}))
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            router,
            Method::PATCH,
            "/api/me/progress/999999",
            Some(&auth),
            Some(json!({"currentTime": 1}))
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // 第二本书的进度（lastUpdate 更大）排在最前。
    let second_progress = send(
        router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.multi_id),
        Some(&auth),
        Some(json!({"currentTime": 10, "lastUpdate": single_last_update + 1})),
    )
    .await;
    assert_eq!(second_progress.status, StatusCode::OK);
    let second_progress_value = second_progress.json();
    assert_eq!(second_progress_value["duration"], 30.0);
    assert_eq!(second_progress_value["currentTime"], 10.0);
    let ratio = second_progress_value["progress"].as_f64().unwrap_or(0.0);
    assert!((ratio - 1.0 / 3.0).abs() < 1e-9, "ratio={ratio}");

    let get_progress = send(
        router,
        Method::GET,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(get_progress.status, StatusCode::OK);
    assert_eq!(get_progress.json()["currentTime"], 30.0);

    let in_progress = send(
        router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(in_progress.status, StatusCode::OK);
    let body = in_progress.json();
    assert_eq!(body["total"], 2);
    assert_eq!(body["page"], 0);
    assert_eq!(body["limit"], 50);
    let results = body["results"].as_array().expect("in progress results");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["id"], h.multi_id.to_string());
    assert_eq!(results[0]["userMediaProgress"]["currentTime"], 10.0);
    assert_eq!(results[1]["id"], h.single_id.to_string());
    assert_eq!(results[1]["userMediaProgress"]["progress"], 0.5);

    let me_after = send(router, Method::GET, "/api/me", Some(&auth), None).await;
    let body = me_after.json();
    assert_eq!(body["mediaProgress"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        body["user"]["mediaProgress"].as_array().map(Vec::len),
        Some(2)
    );

    let detail_with_progress = send(
        router,
        Method::GET,
        &format!("/api/items/{}?include=progress", h.single_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(
        detail_with_progress["userMediaProgress"]["currentTime"],
        30.0
    );

    // ---- 个性化书架 ----
    let personalized = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(personalized.status, StatusCode::OK);
    let body = personalized.json();
    let shelves = body["shelves"].as_array().expect("shelves");
    assert_eq!(shelves.len(), 2);
    assert_eq!(shelves[0]["id"], "continue-listening");
    assert_eq!(shelves[0]["label"], "Continue Listening");
    assert_eq!(shelves[0]["type"], "book");
    assert_eq!(shelves[0]["total"], 2);
    assert_eq!(shelves[0]["entities"].as_array().map(Vec::len), Some(2));
    assert_eq!(shelves[0]["entities"][0]["id"], h.multi_id.to_string());
    assert_eq!(
        shelves[0]["entities"][0]["userMediaProgress"]["currentTime"],
        10.0
    );
    assert_eq!(shelves[1]["id"], "recently-added");
    assert_eq!(shelves[1]["label"], "Recently Added");
    assert_eq!(shelves[1]["type"], "book");
    assert_eq!(shelves[1]["total"], 2);
    assert_eq!(shelves[1]["entities"].as_array().map(Vec::len), Some(2));

    // 完成一本书后：不再出现在 continue-listening / items-in-progress。
    let finished = send(
        router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(json!({"progress": 0.999})),
    )
    .await;
    assert_eq!(finished.status, StatusCode::OK);
    assert_eq!(finished.json()["isFinished"], true);
    assert_eq!(finished.json()["progress"], 0.999);
    let in_progress = send(
        router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(in_progress["total"], 1);
    assert_eq!(in_progress["results"][0]["id"], h.multi_id.to_string());
    let personalized = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", h.root_id),
        Some(&auth),
        None,
    )
    .await
    .json();
    assert_eq!(personalized["shelves"][0]["total"], 1);
    assert_eq!(
        personalized["shelves"][0]["entities"][0]["id"],
        h.multi_id.to_string()
    );

    // ---- 删除进度 ----
    let deleted = send(
        router,
        Method::DELETE,
        &format!("/api/me/progress/{}", h.multi_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(deleted.bytes.is_empty());
    assert_eq!(
        send(
            router,
            Method::GET,
            &format!("/api/me/progress/{}", h.multi_id),
            Some(&auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            router,
            Method::DELETE,
            "/api/me/progress/999999",
            Some(&auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // ---- 登出后令牌立即失效 ----
    let logout = send(router, Method::POST, "/logout", Some(&auth), None).await;
    assert_eq!(logout.status, StatusCode::OK);
    assert_eq!(logout.json(), json!({}));
    assert_eq!(
        send(router, Method::GET, "/api/me", Some(&auth), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // ---- 登录限流：5 次失败后第 6 次 429 + Retry-After ----
    for attempt in 0..5 {
        let response = login(router, "ghost", "wrong").await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }
    let locked = login(router, "ghost", "wrong").await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(locked.headers.get(header::RETRY_AFTER).is_some());
    assert!(locked.json()["error"].is_string());
}

#[tokio::test]
async fn abs_cross_user_isolation_and_disabled_root() {
    let h = harness().await;
    let router = &h.router;

    // 第二个用户 bob：与 alice 的进度必须互不可见。
    let bob = h
        .state
        .users
        .create(&NewUser {
            name: "bob".to_owned(),
            email: None,
            hashed_password: Some(STORED_HASH.to_owned()),
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("bob creates");
    let bob_login = login(router, "bob", CORRECT_PASSWORD).await;
    assert_eq!(bob_login.status, StatusCode::OK);
    let bob_token = bob_login.json()["user"]["token"]
        .as_str()
        .expect("bob token")
        .to_owned();
    let bob_auth = bearer(&bob_token);
    let alice_login = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(alice_login.status, StatusCode::OK);
    let alice_token = alice_login.json()["user"]["token"]
        .as_str()
        .expect("alice token")
        .to_owned();
    let alice_auth = bearer(&alice_token);

    let patched = send(
        router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&bob_auth),
        Some(json!({"currentTime": 15})),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK);
    assert_eq!(patched.json()["userId"], bob.id.to_string());

    let bob_me = send(router, Method::GET, "/api/me", Some(&bob_auth), None)
        .await
        .json();
    assert_eq!(bob_me["mediaProgress"].as_array().map(Vec::len), Some(1));
    assert_eq!(bob_me["mediaProgress"][0]["userId"], bob.id.to_string());

    let alice_me = send(router, Method::GET, "/api/me", Some(&alice_auth), None)
        .await
        .json();
    assert_eq!(alice_me["mediaProgress"], json!([]));
    let alice_in_progress = send(
        router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&alice_auth),
        None,
    )
    .await
    .json();
    assert_eq!(alice_in_progress["total"], 0);
    let alice_detail = send(
        router,
        Method::GET,
        &format!("/api/items/{}?include=progress", h.single_id),
        Some(&alice_auth),
        None,
    )
    .await
    .json();
    assert_eq!(alice_detail["userMediaProgress"], Value::Null);

    let bob_personalized = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", h.root_id),
        Some(&bob_auth),
        None,
    )
    .await
    .json();
    assert_eq!(bob_personalized["shelves"][0]["total"], 1);
    assert_eq!(
        bob_personalized["shelves"][0]["entities"][0]["id"],
        h.single_id.to_string()
    );
    let alice_personalized = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", h.root_id),
        Some(&alice_auth),
        None,
    )
    .await
    .json();
    assert_eq!(alice_personalized["shelves"][0]["total"], 0);

    // token_version 递增后旧令牌立即失效。
    assert!(
        h.state
            .users
            .bump_token_version(bob.id)
            .await
            .expect("bump")
    );
    assert_eq!(
        send(router, Method::GET, "/api/me", Some(&bob_auth), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // 重新登录拿到新令牌（bob 仍处于激活状态）。
    let bob_login_again = login(router, "bob", CORRECT_PASSWORD).await;
    assert_eq!(bob_login_again.status, StatusCode::OK);
    let bob_token2 = bob_login_again.json()["user"]["token"]
        .as_str()
        .expect("bob token 2")
        .to_owned();
    let bob_auth2 = bearer(&bob_token2);

    // 禁用根目录：所有库/条目/媒体端点 404；/api/me 过滤掉该根的进度。
    let updated = h
        .state
        .library
        .update_root(
            h.root_id,
            &LibraryRootPatch {
                enabled: Some(false),
                ..LibraryRootPatch::default()
            },
        )
        .await
        .expect("disable root");
    assert!(!updated.enabled);
    let libraries = send(
        router,
        Method::GET,
        "/api/libraries",
        Some(&alice_auth),
        None,
    )
    .await
    .json();
    assert_eq!(libraries["libraries"], json!([]));
    for uri in [
        format!("/api/libraries/{}", h.root_id),
        format!("/api/libraries/{}/items", h.root_id),
        format!("/api/libraries/{}/personalized", h.root_id),
        format!("/api/libraries/{}/search?q=the", h.root_id),
        format!("/api/items/{}", h.single_id),
        format!("/api/items/{}/cover", h.multi_id),
        format!("/api/items/{}/file/0", h.single_id),
        format!("/api/me/progress/{}", h.single_id),
    ] {
        let response = send(router, Method::GET, &uri, Some(&alice_auth), None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "uri={uri}");
        assert!(!response.text().contains("/books"), "uri={uri}");
    }
    assert_eq!(
        send(
            router,
            Method::POST,
            &format!("/api/items/{}/play", h.single_id),
            Some(&alice_auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            router,
            Method::PATCH,
            &format!("/api/me/progress/{}", h.single_id),
            Some(&alice_auth),
            Some(json!({"currentTime": 1}))
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            router,
            Method::DELETE,
            &format!("/api/me/progress/{}", h.single_id),
            Some(&alice_auth),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    let bob_me = send(router, Method::GET, "/api/me", Some(&bob_auth2), None)
        .await
        .json();
    assert_eq!(bob_me["mediaProgress"], json!([]));
    assert_eq!(bob_me["user"]["mediaProgress"], json!([]));
    let bob_in_progress = send(
        router,
        Method::GET,
        "/api/me/items-in-progress",
        Some(&bob_auth2),
        None,
    )
    .await
    .json();
    assert_eq!(bob_in_progress["total"], 0);

    // 停用用户：已有会话立即 401。
    h.state
        .users
        .update(
            bob.id,
            &UserPatch {
                is_active: Some(false),
                ..UserPatch::default()
            },
        )
        .await
        .expect("deactivate bob");
    assert_eq!(
        send(router, Method::GET, "/api/me", Some(&bob_auth2), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

/// Argon2 并发饱和模拟：前 `remaining_failures` 次校验返回 429 `RateLimited`，之后正常校验。
struct SaturationAuth {
    remaining_failures: AtomicU64,
}

impl EmbyAuth for SaturationAuth {
    fn verify_password<'a>(
        &'a self,
        pw: String,
        encoded_hash: String,
    ) -> Pin<Box<dyn Future<Output = Result<bool, EmbyError>> + Send + 'a>> {
        let remaining = self.remaining_failures.load(Ordering::SeqCst);
        if remaining > 0 {
            self.remaining_failures.fetch_sub(1, Ordering::SeqCst);
            return Box::pin(async move { Err(EmbyError::RateLimited(3)) });
        }
        Box::pin(async move { Ok(pw == CORRECT_PASSWORD && encoded_hash == STORED_HASH) })
    }

    fn dummy_verify<'a>(
        &'a self,
        _pw: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbyError>> + Send + 'a>> {
        let remaining = self.remaining_failures.load(Ordering::SeqCst);
        if remaining > 0 {
            self.remaining_failures.fetch_sub(1, Ordering::SeqCst);
            return Box::pin(async move { Err(EmbyError::RateLimited(3)) });
        }
        Box::pin(async move { Ok(()) })
    }
}

#[tokio::test]
async fn abs_login_preserves_argon2_saturation_429_without_recording_failure() {
    let auth = Arc::new(SaturationAuth {
        remaining_failures: AtomicU64::new(7),
    });
    let h = harness_with_auth(auth.clone()).await;
    let router = &h.router;
    // 7 次瞬时饱和错误（> 5 次失败阈值）：必须是 429 + Retry-After: 3（绝不是 500），
    // 且不得计入凭据失败配额，否则合法口令会被瞬时后端错误锁死。
    for attempt in 0..7 {
        let response = login(router, USERNAME, CORRECT_PASSWORD).await;
        assert_eq!(
            response.status,
            StatusCode::TOO_MANY_REQUESTS,
            "attempt {attempt}"
        );
        assert_eq!(
            response
                .headers
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("3"),
            "attempt {attempt} must preserve Retry-After"
        );
    }
    let ok = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(
        ok.status,
        StatusCode::OK,
        "transient backend saturation must not lock out valid credentials"
    );
}

#[tokio::test]
async fn abs_progress_summaries_are_capped_and_me_is_no_store() {
    let h = harness().await;
    let router = &h.router;
    let login_response = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(login_response.status, StatusCode::OK);
    let token = login_response.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    // 510 条未完成进度（超过 500 行上限与 50 条 Continue Listening 上限）。
    for index in 0..510_i64 {
        let item = h
            .state
            .library
            .upsert_item(&NewLibraryItem::new(
                h.root_id,
                LibraryItemType::Audiobook,
                format!("Bulk {index}"),
                format!("/library/bulk/book-{index}.m4b"),
            ))
            .await
            .expect("bulk item");
        h.state
            .progress
            .upsert(&AudiobookProgress {
                user_id: h.user_id,
                item_id: item.id,
                current_time_secs: 10.0,
                duration_secs: 100.0,
                progress: 0.1,
                is_finished: false,
                last_update_ms: 10_000 + index,
            })
            .await
            .expect("bulk progress");
    }
    let me = send(router, Method::GET, "/api/me", Some(&auth), None).await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(
        me.headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "/api/me must not be cacheable"
    );
    let body = me.json();
    let media_progress = body["mediaProgress"]
        .as_array()
        .expect("mediaProgress array");
    assert_eq!(media_progress.len(), 500);
    assert_eq!(
        body["user"]["mediaProgress"]
            .as_array()
            .expect("user mediaProgress array")
            .len(),
        500
    );
    // 最近更新在前：最后写入的 Bulk 509 必须排第一。
    assert_eq!(media_progress[0]["lastUpdate"], json!(10_000 + 509));

    // /login 与 /authorize 同样受 500 行上限约束。
    let relogin = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(relogin.status, StatusCode::OK);
    assert_eq!(
        relogin.json()["user"]["mediaProgress"]
            .as_array()
            .expect("login mediaProgress")
            .len(),
        500
    );
    let authorize = send(router, Method::POST, "/api/authorize", Some(&auth), None).await;
    assert_eq!(authorize.status, StatusCode::OK);
    assert_eq!(
        authorize.json()["user"]["mediaProgress"]
            .as_array()
            .expect("authorize mediaProgress")
            .len(),
        500
    );

    // /personalized：Continue Listening 最多 50 条，Recently Added 仍为 10 条。
    let personalized = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/personalized", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(personalized.status, StatusCode::OK);
    let body = personalized.json();
    let shelves = body["shelves"].as_array().expect("shelves");
    let continue_shelf = shelves
        .iter()
        .find(|shelf| shelf["id"] == "continue-listening")
        .expect("continue-listening shelf");
    assert_eq!(
        continue_shelf["entities"]
            .as_array()
            .expect("continue entities")
            .len(),
        50
    );
    assert_eq!(continue_shelf["total"], json!(50));
    let recent_shelf = shelves
        .iter()
        .find(|shelf| shelf["id"] == "recently-added")
        .expect("recently-added shelf");
    assert_eq!(
        recent_shelf["entities"]
            .as_array()
            .expect("recent entities")
            .len(),
        10
    );
}

#[tokio::test]
async fn abs_search_is_sql_bounded_and_escapes_like_wildcards() {
    let h = harness().await;
    let router = &h.router;
    let login_response = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(login_response.status, StatusCode::OK);
    let token = login_response.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    for index in 0..60_i64 {
        let mut draft = NewLibraryItem::new(
            h.root_id,
            LibraryItemType::Audiobook,
            format!("Cap Book {index:02}"),
            format!("/library/cap/book-{index}.m4b"),
        );
        draft.artist = Some("Cap Author".to_owned());
        h.state.library.upsert_item(&draft).await.expect("cap book");
    }
    let mut literal = NewLibraryItem::new(
        h.root_id,
        LibraryItemType::Audiobook,
        "100% Literal_Match",
        "/library/cap/literal.m4b".to_owned(),
    );
    literal.artist = Some("Percent Author".to_owned());
    h.state
        .library
        .upsert_item(&literal)
        .await
        .expect("literal book");

    // limit=999 被钳制到 50：过滤与 LIMIT 都在 SQL 中完成。
    let clamped = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=cap&limit=999", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(clamped.status, StatusCode::OK);
    assert_eq!(
        clamped.json()["book"].as_array().expect("book array").len(),
        50
    );
    let limited = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=cap&limit=5", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(limited.status, StatusCode::OK);
    assert_eq!(
        limited.json()["book"].as_array().expect("book array").len(),
        5
    );
    // `%` 与 `_` 必须按字面匹配，不能变成全表通配符。
    let percent = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=%25", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(percent.status, StatusCode::OK);
    let percent_books = percent.json();
    let percent_books = percent_books["book"].as_array().expect("percent books");
    assert_eq!(percent_books.len(), 1);
    assert_eq!(
        percent_books[0]["media"]["metadata"]["title"],
        "100% Literal_Match"
    );
    let underscore = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=_", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(underscore.status, StatusCode::OK);
    let underscore_json = underscore.json();
    let underscore_books = underscore_json["book"]
        .as_array()
        .expect("underscore books");
    assert_eq!(underscore_books.len(), 1);
    assert_eq!(
        underscore_books[0]["media"]["metadata"]["title"],
        "100% Literal_Match"
    );
    // 作者元数据也参与 SQL 匹配（大小写不敏感）。
    let author = send(
        router,
        Method::GET,
        &format!("/api/libraries/{}/search?q=percent%20author", h.root_id),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(author.status, StatusCode::OK);
    let author_json = author.json();
    assert_eq!(
        author_json["book"].as_array().expect("author books").len(),
        1
    );
}

/// 发送带可选 `If-None-Match` 的 GET 并消费响应体（用于封面缓存条件请求）。
async fn send_conditional(
    router: &Router,
    uri: &str,
    authorization: &str,
    if_none_match: Option<&str>,
) -> HttpResponse {
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::AUTHORIZATION, authorization);
    if let Some(etag) = if_none_match {
        builder = builder.header(header::IF_NONE_MATCH, etag);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request builds"))
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads")
        .to_vec();
    HttpResponse {
        status,
        headers,
        bytes,
    }
}

/// 封面缓存：首次 GET 填充缓存；缓存命中（含 304 条件请求）必须取得读取许可并复核
/// 来源元数据；文件未变化返回 304，删除/替换/symlink 化后绝不返回陈旧 304。
#[tokio::test]
async fn abs_cover_cache_validates_before_304_and_revalidates_sources() {
    let h = harness().await;
    let router = &h.router;
    let login_response = login(router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(login_response.status, StatusCode::OK);
    let token = login_response.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let cover_uri = format!("/api/items/{}/cover", h.multi_id);

    // 首次 GET：从 cover.jpg 读取并填充缓存。
    let first = send(router, Method::GET, &cover_uri, Some(&auth), None).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(
        first
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
    let first_len = first.bytes.len().to_string();
    assert_eq!(
        first
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        Some(first_len.as_str())
    );
    assert_eq!(
        first
            .headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|value| value.to_str().ok()),
        Some("sandbox")
    );
    assert_eq!(
        first
            .headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    let etag = first
        .headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_owned();
    assert_eq!(etag.len(), 66);
    assert_eq!(etag, cover_etag(&first.bytes));
    assert_eq!(h.state.cover_cache.len(), 1);
    assert_eq!(h.state.cover_cache.total_bytes(), first.bytes.len());

    let item = h
        .state
        .library
        .get_item(h.multi_id)
        .await
        .expect("item query")
        .expect("multi item");
    let cover_path = PathBuf::from(&item.path).join("cover.jpg");

    // 读取许可耗尽（容量 1）：缓存命中同样必须取得许可；许可被占用时条件 GET 返回 429，
    // 绝不在未复核磁盘新鲜度的情况下返回 304。
    let limited_state = h
        .state
        .clone()
        .with_file_read_semaphore(Arc::new(Semaphore::new(1)));
    let limited_router = build_abs_router(limited_state.clone());
    let held = limited_state
        .file_read_semaphore
        .clone()
        .try_acquire_owned()
        .expect("sole read permit");
    assert_eq!(limited_state.file_read_semaphore.available_permits(), 0);

    let busy = send_conditional(&limited_router, &cover_uri, &auth, Some(etag.as_str())).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS);

    // 释放许可：文件未变化 → 复核通过 → 304，且许可归还（available_permits == 1）。
    drop(held);
    let hits_before = limited_state.cover_cache.hits();
    let conditional =
        send_conditional(&limited_router, &cover_uri, &auth, Some(etag.as_str())).await;
    assert_eq!(conditional.status, StatusCode::NOT_MODIFIED);
    assert!(conditional.bytes.is_empty());
    assert_eq!(
        conditional
            .headers
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(etag.as_str())
    );
    assert_eq!(
        conditional
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("private, max-age=3600")
    );
    assert_eq!(
        conditional
            .headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(limited_state.cover_cache.hits(), hits_before + 1);
    assert_eq!(
        limited_state.file_read_semaphore.available_permits(),
        1,
        "304 must return the read permit after validation"
    );

    // 删除源文件（数据库 updated_at 未变）：条件 GET 必须重新读取并返回 404，绝不返回陈旧 304。
    std::fs::remove_file(&cover_path).expect("remove cover");
    let after_delete =
        send_conditional(&limited_router, &cover_uri, &auth, Some(etag.as_str())).await;
    assert_eq!(
        after_delete.status,
        StatusCode::NOT_FOUND,
        "deleted cover must not return stale 304"
    );
    assert!(h.state.cover_cache.is_empty());

    // 重建 cover.jpg（不同长度/内容）：旧 ETag 不再匹配 → 200 新字节 + 新 ETag。
    let second: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 1, 2, 3, 4, 5, 6, 7, 0xFF, 0xD9];
    write_bytes(&cover_path, &second);
    let reloaded = send_conditional(&limited_router, &cover_uri, &auth, Some(etag.as_str())).await;
    assert_eq!(reloaded.status, StatusCode::OK);
    assert_eq!(reloaded.bytes, second);
    let second_etag = reloaded
        .headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("second etag")
        .to_owned();
    assert_ne!(second_etag, etag);
    assert_eq!(second_etag, cover_etag(&second));

    // 再次修改内容（长度变化）→ 缓存命中后来源复核为过期 → 返回新字节/新 ETag。
    let third: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE2, 9, 9, 9, 0xFF, 0xD9];
    write_bytes(&cover_path, &third);
    let refreshed = send_conditional(
        &limited_router,
        &cover_uri,
        &auth,
        Some(second_etag.as_str()),
    )
    .await;
    assert_eq!(refreshed.status, StatusCode::OK);
    assert_eq!(refreshed.bytes, third);
    let third_etag = cover_etag(&third);
    assert_eq!(
        refreshed
            .headers
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
        Some(third_etag.as_str())
    );
    assert!(h.state.cover_cache.hits() >= 2);

    // 新 ETag 与当前文件匹配：下一次条件 GET 返回 304。
    let fresh = send_conditional(
        &limited_router,
        &cover_uri,
        &auth,
        Some(third_etag.as_str()),
    )
    .await;
    assert_eq!(fresh.status, StatusCode::NOT_MODIFIED);

    // symlink 替换 → 缓存复核失败且重读按 containment 拒绝 → 404。
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alternate = PathBuf::from(&item.path).join("alternate-cover.jpg");
        write_bytes(&alternate, &third);
        std::fs::remove_file(&cover_path).expect("remove cover before symlink");
        symlink(&alternate, &cover_path).expect("symlink cover");
        let rejected = send_conditional(
            &limited_router,
            &cover_uri,
            &auth,
            Some(third_etag.as_str()),
        )
        .await;
        assert_eq!(rejected.status, StatusCode::NOT_FOUND);
        assert!(h.state.cover_cache.is_empty());
    }
}

#[tokio::test]
async fn abs_cover_cache_revalidates_higher_priority_poster_creation() {
    let h = harness().await;
    let login_response = login(&h.router, USERNAME, CORRECT_PASSWORD).await;
    assert_eq!(login_response.status, StatusCode::OK);
    let token = login_response.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let cover_uri = format!("/api/items/{}/cover", h.multi_id);

    let item = h
        .state
        .library
        .get_item(h.multi_id)
        .await
        .expect("item query")
        .expect("multi item");
    let item_dir = PathBuf::from(&item.path);
    let poster_path = item_dir.join("poster.jpg");
    let mut draft = NewLibraryItem::new(
        h.root_id,
        LibraryItemType::Audiobook,
        &item.title,
        &item.path,
    );
    draft.poster_path = Some(poster_path.to_string_lossy().into_owned());
    h.state
        .library
        .upsert_item(&draft)
        .await
        .expect("set poster_path");

    // 首次 GET：poster.jpg 尚不存在（缺席），回退到目录 cover.jpg 并缓存。
    let first = send(&h.router, Method::GET, &cover_uri, Some(&auth), None).await;
    assert_eq!(first.status, StatusCode::OK);
    let etag = first
        .headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_owned();
    let folder_cover = first.bytes.clone();

    // 不更新数据库 updated_at：创建更高优先级 poster.jpg。
    let poster_cover = vec![
        0xFF_u8, 0xD8, 0xFF, 0xE0, b'P', b'O', b'S', b'T', b'E', b'R',
    ];
    write_bytes(&poster_path, &poster_cover);
    let hits_before = h.state.cover_cache.hits();
    let refreshed = send_conditional(&h.router, &cover_uri, &auth, Some(etag.as_str())).await;
    assert_eq!(
        refreshed.status,
        StatusCode::OK,
        "created poster must invalidate cached folder cover"
    );
    assert!(h.state.cover_cache.hits() > hits_before);
    assert_eq!(refreshed.bytes, poster_cover);
    assert_ne!(refreshed.bytes, folder_cover);
    let poster_etag = refreshed
        .headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("poster etag")
        .to_owned();
    assert_ne!(poster_etag, etag);

    let conditional =
        send_conditional(&h.router, &cover_uri, &auth, Some(poster_etag.as_str())).await;
    assert_eq!(conditional.status, StatusCode::NOT_MODIFIED);
}

#[allow(clippy::too_many_arguments)]
async fn send_with_peer(
    router: &Router,
    method: Method,
    uri: &str,
    authorization: Option<&str>,
    body: Option<Vec<u8>>,
    peer: SocketAddr,
    xff: Option<&str>,
    range: Option<&str>,
) -> axum::response::Response {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = authorization {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    if let Some(value) = xff {
        builder = builder.header("x-forwarded-for", value);
    }
    if let Some(value) = range {
        builder = builder.header(header::RANGE, value);
    }
    let body = match body {
        Some(bytes) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    let mut request = builder.body(body).expect("request builds");
    request.extensions_mut().insert(ConnectInfo(peer));
    router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds")
}

#[tokio::test]
async fn abs_playback_proxy_ip_invalid_ino_and_progress_lifecycle() {
    let h = harness_with_options(
        Arc::new(FakeAuth),
        TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies"),
        Duration::from_millis(300),
    )
    .await;
    let token = login(&h.router, USERNAME, CORRECT_PASSWORD).await.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let tracker = h
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let peer = SocketAddr::from(([10, 0, 0, 5], 40_000));

    // 非法 ino 不创建会话。
    let invalid = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/99", h.single_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::NOT_FOUND);
    assert!(tracker.is_empty(), "invalid ino must not register session");

    for bad_xff in [None, Some("bad-ip"), Some("10.0.0.9, bad"), Some("0.0.0.0")] {
        let response = send_with_peer(
            &h.router,
            Method::GET,
            &format!("/api/items/{}/file/0", h.single_id),
            Some(&auth),
            None,
            peer,
            bad_xff,
            Some("bytes=0-10"),
        )
        .await;
        assert!(response.status().is_success());
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("range body");
        assert!(
            tracker.is_empty(),
            "trusted proxy with missing/invalid XFF must not register session: {bad_xff:?}"
        );
    }
    let head = send_with_peer(
        &h.router,
        Method::HEAD,
        &format!("/api/items/{}/file/0", h.single_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert!(head.status().is_success());
    let _ = axum::body::to_bytes(head.into_body(), usize::MAX)
        .await
        .expect("head body");
    assert!(
        tracker.is_empty(),
        "HEAD must not register a playback session"
    );

    let progress_without_stream = send_with_peer(
        &h.router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(br#"{"currentTime": 1.0}"#.to_vec()),
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert_eq!(progress_without_stream.status(), StatusCode::OK);
    assert!(
        tracker.is_empty(),
        "ABS progress refresh must not create a playback session"
    );

    let unsatisfiable = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/0", h.single_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        Some("bytes=999999999-"),
    )
    .await;
    assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    let _ = axum::body::to_bytes(unsatisfiable.into_body(), usize::MAX)
        .await
        .expect("range body");
    assert!(
        tracker.is_empty(),
        "unsatisfiable range must not register a playback session"
    );

    // 可信反代 + XFF 公网 → WAN 会话；Range 分段响应后保留会话。
    let streamed = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/0", h.single_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        Some("bytes=0-10"),
    )
    .await;
    assert_eq!(streamed.status(), StatusCode::PARTIAL_CONTENT);
    let _ = axum::body::to_bytes(streamed.into_body(), usize::MAX)
        .await
        .expect("range body");
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        snapshot[0].client_ip,
        "203.0.113.10".parse::<std::net::IpAddr>().expect("ip")
    );
    assert!(!snapshot[0].is_lan);
    assert_eq!(snapshot[0].bitrate_bps, Some(133));
    assert!(
        snapshot[0].session_key.starts_with("abs:")
            && snapshot[0].session_key.matches(':').count() == 1,
        "ABS session key must be device-only abs:<session.id>, got {}",
        snapshot[0].session_key
    );

    // 进度同步续期：等待超过初始 TTL 后仍在。
    tokio::time::sleep(Duration::from_millis(120)).await;
    let renew = send_with_peer(
        &h.router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(br#"{"currentTime": 5.0}"#.to_vec()),
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert_eq!(renew.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert!(
        !tracker.is_empty(),
        "progress sync must renew the active playback session past original TTL"
    );

    // isFinished=true 不再结束会话，等 TTL 到期。
    let finish = send_with_peer(
        &h.router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(br#"{"isFinished": true}"#.to_vec()),
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert_eq!(finish.status(), StatusCode::OK);
    assert_eq!(tracker.len(), 1, "isFinished must keep the active session");
    let deleted = send_with_peer(
        &h.router,
        Method::DELETE,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        tracker.len(),
        1,
        "deleting progress must keep the active session"
    );
}

#[tokio::test]
async fn abs_multi_file_playback_uses_track_bitrate_and_progress_preserves_it() {
    let h = harness_with_options(
        Arc::new(FakeAuth),
        TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies"),
        Duration::from_secs(90),
    )
    .await;
    let token = login(&h.router, USERNAME, CORRECT_PASSWORD).await.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let tracker = h
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let peer = SocketAddr::from(([10, 0, 0, 5], 40_000));

    let streamed = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/0", h.multi_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        Some("bytes=0-10"),
    )
    .await;
    assert_eq!(streamed.status(), StatusCode::PARTIAL_CONTENT);
    let _ = axum::body::to_bytes(streamed.into_body(), usize::MAX)
        .await
        .expect("range body");
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        snapshot[0].bitrate_bps,
        Some(240),
        "multi-file playback must use the selected track's bitrate"
    );

    let progress = send_with_peer(
        &h.router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.multi_id),
        Some(&auth),
        Some(br#"{"currentTime": 5.0}"#.to_vec()),
        peer,
        Some("203.0.113.10"),
        None,
    )
    .await;
    assert_eq!(progress.status(), StatusCode::OK);
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        snapshot[0].bitrate_bps,
        Some(240),
        "progress refresh must not reset a known bitrate to unknown"
    );
}

#[tokio::test]
async fn abs_progress_for_another_book_renews_session_without_overwriting_ip_or_bitrate() {
    let h = harness_with_options(
        Arc::new(FakeAuth),
        TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies"),
        Duration::from_millis(300),
    )
    .await;
    let token = login(&h.router, USERNAME, CORRECT_PASSWORD).await.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let tracker = h
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let peer = SocketAddr::from(([10, 0, 0, 5], 40_000));

    // A 书（multi_id）track 0 以 240 bps、公网来源建立 WAN 会话。
    let streamed = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/0", h.multi_id),
        Some(&auth),
        None,
        peer,
        Some("203.0.113.10"),
        Some("bytes=0-10"),
    )
    .await;
    assert_eq!(streamed.status(), StatusCode::PARTIAL_CONTENT);
    let _ = axum::body::to_bytes(streamed.into_body(), usize::MAX)
        .await
        .expect("range body");
    let before = tracker.snapshot();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].bitrate_bps, Some(240));
    assert_eq!(
        before[0].client_ip,
        "203.0.113.10".parse::<std::net::IpAddr>().expect("ip")
    );
    assert!(!before[0].is_lan);

    // B 书（single_id，估算 133 bps）的进度 PATCH 来自 LAN 地址：
    // 会话键同为 abs:<session.id>，只应续期，不覆盖正在播放会话的码率/IP/LAN 分类。
    tokio::time::sleep(Duration::from_millis(120)).await;
    let progress = send_with_peer(
        &h.router,
        Method::PATCH,
        &format!("/api/me/progress/{}", h.single_id),
        Some(&auth),
        Some(br#"{"currentTime": 5.0}"#.to_vec()),
        peer,
        Some("192.168.1.50"),
        None,
    )
    .await;
    assert_eq!(progress.status(), StatusCode::OK);
    let after = tracker.snapshot();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].bitrate_bps, before[0].bitrate_bps,
        "progress for another book must not overwrite the active session bitrate"
    );
    assert_eq!(
        after[0].client_ip, before[0].client_ip,
        "progress for another book must not overwrite the active session client IP"
    );
    assert_eq!(
        after[0].is_lan, before[0].is_lan,
        "progress for another book must not overwrite the active session LAN classification"
    );
    assert_eq!(
        after[0].session_key, before[0].session_key,
        "progress for another book must not replace the active session key"
    );

    // 原 TTL 已过：进度 PATCH 必须已把会话续到新的 TTL 之后。
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(
        tracker.snapshot(),
        before,
        "progress for another book must renew the active session past its original TTL"
    );
}

#[tokio::test]
async fn abs_untrusted_peer_cannot_spoof_lan_with_forwarded_for() {
    let h = harness_with_options(
        Arc::new(FakeAuth),
        TrustedProxies::empty(),
        Duration::from_secs(90),
    )
    .await;
    let token = login(&h.router, USERNAME, CORRECT_PASSWORD).await.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let tracker = h
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let streamed = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/0", h.single_id),
        Some(&auth),
        None,
        SocketAddr::from(([198, 51, 100, 9], 40_000)),
        Some("127.0.0.1"),
        Some("bytes=0-10"),
    )
    .await;
    assert_eq!(streamed.status(), StatusCode::PARTIAL_CONTENT);
    let _ = axum::body::to_bytes(streamed.into_body(), usize::MAX)
        .await
        .expect("range body");
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        snapshot[0].client_ip,
        "198.51.100.9".parse::<std::net::IpAddr>().expect("ip")
    );
    assert!(
        !snapshot[0].is_lan,
        "untrusted X-Forwarded-For must be ignored"
    );
}

#[tokio::test]
async fn abs_long_stream_renews_past_short_ttl_and_waits_for_ttl_after_eof() {
    let h = harness_with_options(
        Arc::new(FakeAuth),
        TrustedProxies::empty(),
        Duration::from_millis(240),
    )
    .await;
    let token = login(&h.router, USERNAME, CORRECT_PASSWORD).await.json()["user"]["token"]
        .as_str()
        .expect("token")
        .to_owned();
    let auth = bearer(&token);
    let tracker = h
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let long_path = h.books_dir.join("Long.m4b");
    let payload = vec![0x5A_u8; 1024 * 1024];
    std::fs::write(&long_path, &payload).expect("long book writes");
    let mut draft = NewLibraryItem::new(
        h.root_id,
        LibraryItemType::Audiobook,
        "Long Book",
        long_path.to_string_lossy().into_owned(),
    );
    draft.file_size = Some(payload.len() as i64);
    draft.duration_ticks = Some(600_000_000);
    draft.container = Some("m4b".to_owned());
    draft.media_streams = vec![MediaStream::new(0, MediaStreamType::Audio, "aac")];
    let long = h
        .state
        .library
        .upsert_item(&draft)
        .await
        .expect("long item creates");

    let response = send_with_peer(
        &h.router,
        Method::GET,
        &format!("/api/items/{}/file/0", long.id),
        Some(&auth),
        None,
        SocketAddr::from(([127, 0, 0, 1], 40_000)),
        None,
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let started = std::time::Instant::now();
    let mut chunks = 0usize;
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        chunk.expect("chunk");
        chunks += 1;
        assert!(
            !tracker.is_empty(),
            "session expired mid-stream at chunk {chunks}"
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    assert!(chunks >= 4, "expected multiple chunks, got {chunks}");
    assert!(
        started.elapsed() > Duration::from_millis(240),
        "stream must outlive TTL to exercise guard renewal"
    );
    assert_eq!(tracker.len(), 1, "EOF must leave session to TTL");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        tracker.is_empty(),
        "session expires after TTL once data stops"
    );
}
