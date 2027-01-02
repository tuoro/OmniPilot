//! Phase 8A 端到端集成测试：Emby 认证/双路径、跨用户越权、扫描建库、Range/字幕/STRM、
//! 播放进度/Resume/PlayedItems 与自定义 markers 透传。

mod common;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Request, StatusCode};
use common::{Auth, HttpResponse, Session, TempDir, TestApp};
use omni_core::PlaybackSessionTracker;
use omni_server::build_emby_app;
use omni_storage::{
    LibraryItemFilter, LibraryItemType, LibraryRootKind, NewLibraryItem, NewLibraryRoot,
};
use serde_json::{Value, json};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

const ADMIN_PW: &str = "EmbyTestPass123!";
const BOB_PW: &str = "BobTestPass456!";
const API_KEY: &str = "emby-phase8-api-key-0123456789abcdef";

async fn setup_app(label: &str) -> (TestApp, Session) {
    let app = TestApp::new(label).await;
    let response = app.initialize("admin", ADMIN_PW, API_KEY).await;
    assert_eq!(
        response.status,
        StatusCode::CREATED,
        "init failed: {}",
        response.text()
    );
    let session = app.login("admin", ADMIN_PW).await;
    (app, session)
}

async fn send(
    router: &Router,
    method: Method,
    path: &str,
    token: &str,
    extra: &[(&str, &str)],
    body: Option<&Value>,
) -> HttpResponse {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json");
    if !token.is_empty() {
        builder = builder.header("x-emby-token", token);
    }
    for (name, value) in extra {
        builder = builder.header(*name, *value);
    }
    let payload = match body {
        Some(value) => Body::from(serde_json::to_vec(value).expect("body serializes")),
        None => Body::empty(),
    };
    let mut request = builder.body(payload).expect("request builds");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 32 * 1024 * 1024)
        .await
        .expect("body collects")
        .to_vec();
    HttpResponse {
        status,
        headers,
        bytes,
    }
}

fn header_text(response: &HttpResponse, name: &str) -> String {
    response
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

async fn emby_login(router: &Router, username: &str, pw: &str) -> (String, i64) {
    let response = send(
        router,
        Method::POST,
        "/Users/AuthenticateByName",
        "",
        &[],
        Some(&json!({"Username": username, "Pw": pw})),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "emby login failed: {}",
        response.text()
    );
    let body = response.json();
    let token = body["AccessToken"]
        .as_str()
        .expect("access token present")
        .to_owned();
    let uid = body["UserId"]
        .as_str()
        .expect("user id present")
        .parse::<i64>()
        .expect("user id numeric");
    (token, uid)
}

async fn create_root(app: &TestApp, session: &Session, body: Value) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&session.access_token),
            Some(&body),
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

fn chapter_atom(start_ns: u64, end_ns: u64, name: &str) -> Vec<u8> {
    let mut atom = Vec::new();
    atom.extend(ebml_uint(&[0x91], start_ns));
    atom.extend(ebml_uint(&[0x92], end_ns));
    let display = ebml_text(&[0x85], name);
    atom.extend(ebml(&[0x80], &display));
    ebml(&[0xB6], &atom)
}

/// 构造最小但可被纯 Rust 探测解析的 MKV：120 秒、H.264 1080p、AAC 双声道、
/// ASS 内封字幕，以及 Opening(0-60s) / Ending(110-120s) 两个章节。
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

    let mut subtitle = Vec::new();
    subtitle.extend(ebml_uint(&[0xD7], 3));
    subtitle.extend(ebml_uint(&[0x83], 17));
    subtitle.extend(ebml_text(&[0x86], "S_TEXT/ASS"));
    subtitle.extend(ebml_text(&[0x22, 0xB5, 0x9C], "eng"));
    subtitle.extend(ebml_uint(&[0x88], 1));
    let subtitle_entry = ebml(&[0xAE], &subtitle);

    let mut tracks = Vec::new();
    tracks.extend(video_entry);
    tracks.extend(audio_entry);
    tracks.extend(subtitle_entry);
    let tracks_element = ebml(&[0x16, 0x54, 0xAE, 0x6B], &tracks);

    let mut chapter_atoms = Vec::new();
    chapter_atoms.extend(chapter_atom(0, 60_000_000_000, "Opening"));
    chapter_atoms.extend(chapter_atom(110_000_000_000, 120_000_000_000, "Ending"));
    let chapters_element = ebml(
        &[0x10, 0x43, 0xA1, 0x29],
        &ebml(&[0x45, 0xB9], &chapter_atoms),
    );

    let mut segment = Vec::new();
    segment.extend(info_element);
    segment.extend(tracks_element);
    segment.extend(chapters_element);

    let mut out = Vec::new();
    out.extend(ebml(&[0x1A, 0x45, 0xDF, 0xA3], &[]));
    out.extend([
        0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ]);
    out.extend(segment);
    out.extend(ebml(&[0xEC], &[0u8; 64]));
    out
}

fn build_wav_fixture() -> Vec<u8> {
    let data_len = 800_u32;
    let mut out = Vec::new();
    out.extend(b"RIFF");
    out.extend((36 + data_len).to_le_bytes());
    out.extend(b"WAVE");
    out.extend(b"fmt ");
    out.extend(16_u32.to_le_bytes());
    out.extend(1_u16.to_le_bytes());
    out.extend(1_u16.to_le_bytes());
    out.extend(8_000_u32.to_le_bytes());
    out.extend(8_000_u32.to_le_bytes());
    out.extend(1_u16.to_le_bytes());
    out.extend(8_u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data_len.to_le_bytes());
    out.extend(vec![128_u8; data_len as usize]);
    out
}

fn build_wav_with_cover_fixture() -> Vec<u8> {
    let mut apic_body = Vec::new();
    apic_body.push(0);
    apic_body.extend_from_slice(b"image/jpeg");
    apic_body.push(0);
    apic_body.push(3);
    apic_body.push(0);
    apic_body.extend_from_slice(JPEG_BYTES);
    let mut frame = Vec::new();
    frame.extend_from_slice(b"APIC");
    frame.extend_from_slice(
        &u32::try_from(apic_body.len())
            .expect("apic len")
            .to_be_bytes(),
    );
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&apic_body);
    let frames_len = frame.len();
    let mut tag = Vec::new();
    tag.extend_from_slice(b"ID3");
    tag.extend_from_slice(&[3, 0, 0]);
    tag.extend_from_slice(&[
        u8::try_from((frames_len >> 21) & 0x7F).unwrap_or(0),
        u8::try_from((frames_len >> 14) & 0x7F).unwrap_or(0),
        u8::try_from((frames_len >> 7) & 0x7F).unwrap_or(0),
        u8::try_from(frames_len & 0x7F).unwrap_or(0),
    ]);
    tag.extend_from_slice(&frame);
    let data_len = 800_u32;
    let mut chunks = Vec::new();
    chunks.extend_from_slice(b"fmt ");
    chunks.extend_from_slice(&16_u32.to_le_bytes());
    chunks.extend_from_slice(&1_u16.to_le_bytes());
    chunks.extend_from_slice(&1_u16.to_le_bytes());
    chunks.extend_from_slice(&8_000_u32.to_le_bytes());
    chunks.extend_from_slice(&8_000_u32.to_le_bytes());
    chunks.extend_from_slice(&1_u16.to_le_bytes());
    chunks.extend_from_slice(&8_u16.to_le_bytes());
    chunks.extend_from_slice(b"data");
    chunks.extend_from_slice(&data_len.to_le_bytes());
    chunks.extend(vec![128_u8; data_len as usize]);
    chunks.extend_from_slice(b"ID3 ");
    chunks.extend_from_slice(&u32::try_from(tag.len()).expect("tag len").to_le_bytes());
    chunks.extend_from_slice(&tag);
    if tag.len() % 2 == 1 {
        chunks.push(0);
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(
        &u32::try_from(4 + chunks.len())
            .expect("riff len")
            .to_le_bytes(),
    );
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(&chunks);
    out
}

const JPEG_BYTES: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0xFF, 0xD9,
];
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDRphase8";
const ASS_CONTENT: &str = "[Script Info]\nTitle: Test\n\n[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello\n";

struct MovieFixture {
    _media_dir: TempDir,
    root_path: std::path::PathBuf,
    mkv_path: std::path::PathBuf,
    mkv_bytes: Vec<u8>,
}

fn build_movie_fixture(label: &str) -> MovieFixture {
    let media_dir = TempDir::new(label);
    let root_path = media_dir.path.join("movies");
    let movie_dir = root_path.join("Inception (2010)");
    let remote_dir = root_path.join("Remote Film (2021)");
    std::fs::create_dir_all(&movie_dir).expect("movie dir");
    std::fs::create_dir_all(&remote_dir).expect("remote dir");
    let mkv_path = movie_dir.join("Inception (2010).mkv");
    let mkv_bytes = build_mkv_fixture();
    std::fs::write(&mkv_path, &mkv_bytes).expect("mkv write");
    std::fs::write(
        movie_dir.join("Inception (2010).nfo"),
        "<movie><title>Inception</title><originaltitle>Inception</originaltitle><year>2010</year><plot>Dream heist</plot><tmdbid>27205</tmdbid><imdbid>tt1375666</imdbid></movie>",
    )
    .expect("nfo write");
    std::fs::write(movie_dir.join("poster.jpg"), JPEG_BYTES).expect("poster write");
    std::fs::write(movie_dir.join("fanart.png"), PNG_BYTES).expect("fanart write");
    std::fs::write(movie_dir.join("Inception (2010).zh.ass"), ASS_CONTENT).expect("ass write");

    let remote_strm_path = remote_dir.join("Remote Film.strm");
    std::fs::write(
        &remote_strm_path,
        "http://nas.local:8080/media/remote.mkv\n",
    )
    .expect("strm write");
    std::fs::write(
        remote_dir.join("Remote Film.nfo"),
        "<movie><title>Remote Film</title><year>2021</year></movie>",
    )
    .expect("remote nfo write");
    std::fs::write(remote_dir.join("poster.png"), PNG_BYTES).expect("remote poster write");

    MovieFixture {
        _media_dir: media_dir,
        root_path,
        mkv_path,
        mkv_bytes,
    }
}

async fn setup_movie_library(app: &TestApp, session: &Session, fixture: &MovieFixture) -> i64 {
    let root_id = create_root(
        app,
        session,
        json!({
            "name": "Movies",
            "kind": "movies",
            "path": fixture.root_path.to_string_lossy(),
            "strm_enabled": true,
            "strm_allowed_hosts": ["nas.local"]
        }),
    )
    .await;
    let stats = scan_root(app, session, root_id).await;
    assert_eq!(stats["files_seen"], 2, "stats: {stats}");
    assert_eq!(stats["files_scanned"], 2, "stats: {stats}");
    assert_eq!(stats["items_added"], 2, "stats: {stats}");
    assert_eq!(stats["errors"], 0, "stats: {stats}");
    root_id
}

#[tokio::test]
async fn emby_login_dual_prefix_cross_user_and_token_invalidation() {
    let (app, session) = setup_app("phase8-auth").await;
    let router = build_emby_app(&app.state);
    let admin_id = session.user["id"].as_i64().expect("admin id");

    // 公共端点：根路径与 /emby 前缀双挂载。
    for path in ["/System/Info/Public", "/emby/System/Info/Public"] {
        let response = send(&router, Method::GET, path, "", &[], None).await;
        assert_eq!(response.status, StatusCode::OK, "path {path}");
        let body = response.json();
        assert_eq!(body["ServerName"], "OmniPilot");
        assert_eq!(body["ProductName"], "OmniPilot");
        assert!(body["Id"].as_str().is_some());
    }
    for path in ["/System/Ping", "/emby/System/Ping"] {
        let response = send(&router, Method::GET, path, "", &[], None).await;
        assert_eq!(response.status, StatusCode::OK, "path {path}");
        assert!(response.text().contains("Emby"));
    }
    // /System/Info 需要认证。
    let response = send(&router, Method::GET, "/System/Info", "", &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    // 登录（根路径与 /emby 前缀）。
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    assert_eq!(uid, admin_id);
    let (prefixed_token, prefixed_uid) = emby_login(&router, "admin", ADMIN_PW).await;
    assert_eq!(prefixed_uid, admin_id);
    let prefixed_login = send(
        &router,
        Method::POST,
        "/emby/Users/AuthenticateByName",
        "",
        &[],
        Some(&json!({"Username": "admin", "Pw": ADMIN_PW})),
    )
    .await;
    assert_eq!(prefixed_login.status, StatusCode::OK);
    assert!(prefixed_login.json()["AccessToken"].as_str().is_some());
    assert_eq!(
        header_text(&prefixed_login, "cache-control"),
        "no-store",
        "Emby login responses must never be cached"
    );

    // 错误密码与未知用户 => 401。
    let bad = send(
        &router,
        Method::POST,
        "/Users/AuthenticateByName",
        "",
        &[],
        Some(&json!({"Username": "admin", "Pw": "wrong-password"})),
    )
    .await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    let unknown = send(
        &router,
        Method::POST,
        "/Users/AuthenticateByName",
        "",
        &[],
        Some(&json!({"Username": "nobody", "Pw": "whatever"})),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);

    // 令牌提取：X-Emby-Token / X-MediaBrowser-Token / Authorization: MediaBrowser /
    // X-Emby-Authorization / ?api_key=。
    let response = send(&router, Method::GET, "/Users/Me", &token, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json()["Name"], "admin");
    let media_browser_auth = format!(
        "MediaBrowser Client=\"TestClient\", Device=\"Mac\", DeviceId=\"dev-1\", Version=\"1.0\", Token=\"{token}\""
    );
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        "",
        &[("Authorization", &media_browser_auth)],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        "",
        &[("X-Emby-Authorization", &media_browser_auth)],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        "",
        &[("X-MediaBrowser-Token", &token)],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/Me?api_key={token}"),
        "",
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(&router, Method::GET, "/Users/Me", "bogus-token", &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    // 主管理端口不接受 ?api_key= 作为 Emby 令牌。
    let main_api = app
        .request(
            Method::GET,
            &format!("/api/v1/users/me?api_key={token}"),
            Auth::None,
            None,
        )
        .await;
    assert_eq!(main_api.status, StatusCode::UNAUTHORIZED);

    // 自访问与跨用户越权（403）。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    for path in [
        format!("/Users/{}/Views", admin_id + 1),
        format!("/Users/{}/Items", admin_id + 1),
        format!("/Users/{}/Items/Counts", admin_id + 1),
        format!("/Users/{}/Items/Latest", admin_id + 1),
        format!("/Users/{}/Items/Resume", admin_id + 1),
    ] {
        let response = send(&router, Method::GET, &path, &token, &[], None).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "path {path}");
    }

    // 创建普通用户 bob。
    let created = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&session.access_token),
            Some(&json!({"name": "bob", "password": BOB_PW})),
        )
        .await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "create bob failed: {}",
        created.text()
    );
    let bob_id = created.json()["id"].as_i64().expect("bob id");
    let (bob_token, bob_uid) = emby_login(&router, "bob", BOB_PW).await;
    assert_eq!(bob_uid, bob_id);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{admin_id}"),
        &bob_token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{bob_id}"),
        &bob_token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    // admin 也不能越权访问 bob 的 uid 资源（统一 403）。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{bob_id}/Items"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);

    // 停用 bob => bob 的 Emby token 立即失效；重新启用后旧 token 仍失效。
    let disabled = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{bob_id}"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"is_active": false})),
        )
        .await;
    assert_eq!(
        disabled.status,
        StatusCode::OK,
        "disable: {}",
        disabled.text()
    );
    let response = send(&router, Method::GET, "/Users/Me", &bob_token, &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    let enabled = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{bob_id}"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"is_active": true})),
        )
        .await;
    assert_eq!(enabled.status, StatusCode::OK);
    let response = send(&router, Method::GET, "/Users/Me", &bob_token, &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    // 重新登录后可用；修改密码后旧 token 立即失效。
    let (bob_token2, _) = emby_login(&router, "bob", BOB_PW).await;
    let response = send(&router, Method::GET, "/Users/Me", &bob_token2, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);
    let changed = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{bob_id}"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"password": "BobNewPass789!"})),
        )
        .await;
    assert_eq!(
        changed.status,
        StatusCode::OK,
        "change pw: {}",
        changed.text()
    );
    let response = send(&router, Method::GET, "/Users/Me", &bob_token2, &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    // 登录限流复用：同一用户名连续 5 次失败后第 6 次返回 429 + Retry-After。
    for _ in 0..5 {
        let failed = send(
            &router,
            Method::POST,
            "/Users/AuthenticateByName",
            "",
            &[],
            Some(&json!({"Username": "ghost", "Pw": "bad-password"})),
        )
        .await;
        assert_eq!(failed.status, StatusCode::UNAUTHORIZED);
    }
    let limited = send(
        &router,
        Method::POST,
        "/Users/AuthenticateByName",
        "",
        &[],
        Some(&json!({"Username": "ghost", "Pw": "bad-password"})),
    )
    .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!header_text(&limited, "retry-after").is_empty());

    // admin 主 API 登出（token_version 递增）=> 两个旧 Emby token 全部立即失效。
    let logout = app
        .request(
            Method::POST,
            "/api/v1/auth/logout",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    for old in [&token, &prefixed_token] {
        let response = send(&router, Method::GET, "/Users/Me", old, &[], None).await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    // 主 API 旧 token 同样失效。
    let main_me = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(main_me.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn movie_scan_items_playback_range_subtitles_strm_and_markers() {
    let (app, session) = setup_app("phase8-movies").await;
    let fixture = build_movie_fixture("phase8-movies-media");
    let root_id = setup_movie_library(&app, &session, &fixture).await;
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;

    // Views（根路径与 /emby 前缀）。
    for path in [
        format!("/Users/{uid}/Views"),
        format!("/emby/Users/{uid}/Views"),
    ] {
        let response = send(&router, Method::GET, &path, &token, &[], None).await;
        assert_eq!(response.status, StatusCode::OK, "path {path}");
        let body = response.json();
        let views = body["Items"].as_array().expect("views array");
        assert_eq!(views.len(), 1);
        assert_eq!(views[0]["Id"], root_id.to_string());
        assert_eq!(views[0]["CollectionType"], "movies");
        assert_eq!(body["TotalRecordCount"], 1);
    }

    // Items（递归 + 类型 + 排序）。
    let items_path = format!(
        "/Users/{uid}/Items?ParentId={root_id}&Recursive=true&IncludeItemTypes=Movie&SortBy=SortName&SortOrder=Ascending"
    );
    let response = send(&router, Method::GET, &items_path, &token, &[], None).await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "items: {}",
        response.text()
    );
    let body = response.json();
    let items = body["Items"].as_array().expect("items array");
    assert_eq!(items.len(), 2, "items: {body}");
    assert_eq!(body["TotalRecordCount"], 2);
    let inception = items
        .iter()
        .find(|item| item["Name"] == "Inception")
        .expect("Inception present");
    let remote = items
        .iter()
        .find(|item| item["Name"] == "Remote Film")
        .expect("Remote Film present");
    assert_eq!(inception["Type"], "Movie");
    assert_eq!(inception["ProductionYear"], 2010);
    assert_eq!(inception["Overview"], "Dream heist");
    assert_eq!(inception["ProviderIds"]["Tmdb"], "27205");
    assert_eq!(inception["ProviderIds"]["Imdb"], "tt1375666");
    assert_eq!(inception["RunTimeTicks"], 1_200_000_000_i64);
    assert!(inception["ImageTags"]["Primary"].is_string());
    assert!(
        inception["BackdropImageTags"]
            .as_array()
            .is_some_and(|tags| !tags.is_empty())
    );
    let inception_id = inception["Id"].as_str().expect("id").to_owned();
    let remote_id = remote["Id"].as_str().expect("remote id").to_owned();
    // 非播放接口绝不泄露 .strm 原始 URL。
    assert!(
        !response.text().contains("nas.local"),
        "Items response leaked strm URL"
    );
    assert!(!response.text().contains("http://"));

    // 搜索与分页。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?SearchTerm=Inception"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.json()["TotalRecordCount"], 1);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true&StartIndex=1&Limit=1"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.json()["Items"].as_array().map(Vec::len), Some(1));
    assert_eq!(response.json()["TotalRecordCount"], 2);

    // 单条目详情。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/{inception_id}"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json()["Name"], "Inception");
    let missing = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/999999"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    // Latest / Counts。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Latest?ParentId={root_id}&Limit=10"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json().as_array().map(Vec::len), Some(2));
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Counts"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let counts = response.json();
    assert_eq!(counts["MovieCount"], 2);
    assert_eq!(counts["ItemCount"], 2);
    assert_eq!(counts["SeriesCount"], 0);

    // MinDateLastSavedForUser 增量同步。
    let canonical_mkv = std::fs::canonicalize(&fixture.mkv_path).expect("canonical mkv");
    let canonical_mkv_string = canonical_mkv.to_string_lossy().into_owned();
    let existing = app
        .state
        .library
        .find_item_by_path(root_id, &canonical_mkv_string)
        .await
        .expect("find item")
        .expect("item exists");
    let old_updated = existing.updated_at;
    let future_filter = format!(
        "/Users/{uid}/Items?ParentId={root_id}&Recursive=true&MinDateLastSavedForUser={}",
        old_updated + 1000
    );
    let response = send(&router, Method::GET, &future_filter, &token, &[], None).await;
    assert_eq!(response.json()["TotalRecordCount"], 0);
    // 修改 MKV（Void 元素扩容 1 字节，保持 EBML 合法）后重扫 => 仅该条目更新。
    let mut changed = fixture.mkv_bytes.clone();
    let size_offset = changed.len() - 65;
    changed[size_offset] = 0x80 | 65;
    changed.push(0);
    std::fs::write(&fixture.mkv_path, &changed).expect("rewrite mkv");
    let rescan = scan_root(&app, &session, root_id).await;
    assert_eq!(rescan["files_seen"], 2, "rescan: {rescan}");
    assert_eq!(rescan["skipped_unchanged"], 1, "rescan: {rescan}");
    assert_eq!(rescan["files_scanned"], 1, "rescan: {rescan}");
    assert_eq!(rescan["items_updated"], 1, "rescan: {rescan}");
    let updated = app
        .state
        .library
        .find_item_by_path(root_id, &canonical_mkv_string)
        .await
        .expect("find updated")
        .expect("updated item");
    assert!(updated.updated_at > old_updated);
    let incremental = format!(
        "/Users/{uid}/Items?ParentId={root_id}&Recursive=true&MinDateLastSavedForUser={}",
        old_updated + 1
    );
    let response = send(&router, Method::GET, &incremental, &token, &[], None).await;
    let incremental_body = response.json();
    assert_eq!(
        incremental_body["TotalRecordCount"], 1,
        "body: {incremental_body}"
    );
    assert_eq!(incremental_body["Items"][0]["Name"], "Inception");

    // PlaybackInfo（GET/POST）与 Direct Play 能力。
    for (method, path) in [
        (Method::GET, format!("/Items/{inception_id}/PlaybackInfo")),
        (
            Method::POST,
            format!("/emby/Items/{inception_id}/PlaybackInfo"),
        ),
    ] {
        let body = if method == Method::POST {
            Some(json!({"DeviceProfile": {}}))
        } else {
            None
        };
        let response = send(&router, method, &path, &token, &[], body.as_ref()).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "playback: {}",
            response.text()
        );
        assert_eq!(header_text(&response, "cache-control"), "no-store");
        let info = response.json();
        let source = &info["MediaSources"][0];
        assert_eq!(
            source["Path"],
            format!("/library/{root_id}/Inception (2010)/Inception (2010).mkv"),
            "MediaSources[].Path must be a relative virtual path"
        );
        assert_eq!(source["SupportsDirectPlay"], true);
        assert_eq!(source["SupportsDirectStream"], true);
        assert_eq!(source["SupportsTranscoding"], false);
        assert_eq!(info["SupportsDirectPlay"], true);
        assert_eq!(info["SupportsTranscoding"], false);
        let streams = source["MediaStreams"]
            .as_array()
            .or_else(|| source["MediaStreams"].as_array());
        let streams = streams.expect("media streams present");
        assert_eq!(streams.len(), 4, "streams: {streams:?}");
        let video = streams
            .iter()
            .find(|stream| stream["Type"] == "Video")
            .expect("video stream");
        assert_eq!(video["Codec"], "h264");
        assert_eq!(video["Width"], 1920);
        assert_eq!(video["Height"], 1080);
        let external = streams
            .iter()
            .find(|stream| stream["Type"] == "Subtitle" && stream["IsExternal"] == true)
            .expect("external subtitle");
        assert_eq!(external["Codec"], "ass");
        assert_eq!(external["Language"], "zh");
        let external_path = external["Path"].as_str().expect("external path");
        assert!(
            external_path.starts_with(&format!("/library/{root_id}/")),
            "subtitle Path must be virtual: {external_path}"
        );
        assert!(external_path.ends_with(".ass"));
        assert!(
            !external_path.contains(&fixture.root_path.to_string_lossy().to_string()),
            "subtitle Path leaked host path: {external_path}"
        );
        let chapters = source["Chapters"].as_array().expect("chapters");
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0]["Name"], "Opening");
        assert_eq!(chapters[1]["Name"], "Ending");
        assert_eq!(info["IntroStart"], 0);
        assert_eq!(info["IntroEnd"], 600_000_000_i64);
        assert_eq!(info["CreditsStart"], 1_100_000_000_i64);
        let markers = info["Markers"].as_array().expect("markers");
        assert!(markers.iter().any(|marker| marker["Type"] == "IntroStart"));
        assert!(markers.iter().any(|marker| marker["Type"] == "IntroEnd"));
        assert!(
            markers
                .iter()
                .any(|marker| marker["Type"] == "CreditsStart")
        );
        let direct = source["DirectStreamUrl"].as_str().expect("direct url");
        assert!(direct.contains(&format!("/Videos/{inception_id}/stream")));
        assert!(direct.contains("api_key="));
    }

    // HTTP Range 206 精确字节 + 416 越界（根路径与 /emby 前缀）。
    let current_len = std::fs::metadata(&fixture.mkv_path)
        .expect("mkv metadata")
        .len();
    let range_headers = [("Range", "bytes=0-15")];
    for path in [
        format!("/Videos/{inception_id}/stream"),
        format!("/emby/Videos/{inception_id}/stream"),
        format!("/Videos/{inception_id}/stream.mkv"),
    ] {
        let response = send(&router, Method::GET, &path, &token, &range_headers, None).await;
        assert_eq!(response.status, StatusCode::PARTIAL_CONTENT, "path {path}");
        assert_eq!(response.bytes, fixture.mkv_bytes[..16]);
        assert_eq!(
            header_text(&response, "content-range"),
            format!("bytes 0-15/{current_len}")
        );
        assert_eq!(header_text(&response, "content-length"), "16");
        assert_eq!(header_text(&response, "accept-ranges"), "bytes");
    }
    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{inception_id}/stream"),
        &token,
        &[("Range", "bytes=99999999-")],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        header_text(&response, "content-range"),
        format!("bytes */{current_len}")
    );
    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{inception_id}/stream"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        response.bytes.len(),
        usize::try_from(current_len).unwrap_or(0)
    );
    // HEAD 请求不返回响应体。
    let response = send(
        &router,
        Method::HEAD,
        &format!("/Videos/{inception_id}/stream"),
        &token,
        &[("Range", "bytes=0-15")],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::PARTIAL_CONTENT);
    assert!(response.bytes.is_empty());
    // 未认证访问流端点。
    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{inception_id}/stream"),
        "",
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    // 外挂字幕下载。
    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{inception_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    let subtitle_index = info["MediaSources"][0]["MediaStreams"]
        .as_array()
        .expect("streams")
        .iter()
        .find(|stream| stream["IsExternal"] == true)
        .and_then(|stream| stream["Index"].as_i64())
        .expect("subtitle index");
    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{inception_id}/{inception_id}/Subtitles/{subtitle_index}/Stream.ass"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "subtitle: {}",
        response.text()
    );
    assert_eq!(response.text(), ASS_CONTENT);
    let response = send(
        &router,
        Method::GET,
        &format!(
            "/emby/Videos/{inception_id}/{inception_id}/Subtitles/{subtitle_index}/Stream.ass"
        ),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{inception_id}/wrong-source/Subtitles/{subtitle_index}/Stream.ass"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // 本地海报 / 背景图：魔数嗅探 + nosniff + CSP sandbox。
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{inception_id}/Images/Primary"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/jpeg");
    assert_eq!(header_text(&response, "x-content-type-options"), "nosniff");
    assert_eq!(header_text(&response, "content-security-policy"), "sandbox");
    assert_eq!(response.bytes, JPEG_BYTES);
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{inception_id}/Images/Backdrop"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/png");
    assert_eq!(response.bytes, PNG_BYTES);
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{remote_id}/Images/Primary"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.bytes, PNG_BYTES);

    // .strm 播放仅 302：Location + no-store + no-referrer；服务端不代拉流量。
    let strm_info = send(
        &router,
        Method::GET,
        &format!("/Items/{remote_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(strm_info["MediaSources"][0]["SupportsDirectPlay"], true);
    assert!(!strm_info.to_string().contains("nas.local"));
    for path in [
        format!("/Videos/{remote_id}/stream"),
        format!("/emby/Videos/{remote_id}/stream"),
    ] {
        let response = send(
            &router,
            Method::GET,
            &path,
            &token,
            &[("Range", "bytes=0-15")],
            None,
        )
        .await;
        assert_eq!(response.status, StatusCode::FOUND, "path {path}");
        assert_eq!(
            header_text(&response, "location"),
            "http://nas.local:8080/media/remote.mkv"
        );
        assert_eq!(header_text(&response, "cache-control"), "private, no-store");
        assert_eq!(header_text(&response, "referrer-policy"), "no-referrer");
        assert!(response.bytes.is_empty());
    }

    // 主机白名单在播放时重新校验：更新白名单后 302 立即被拒绝。
    let patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/roots/{root_id}"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"strm_allowed_hosts": ["other.local"]})),
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "patch root: {}", patch.text());
    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{remote_id}/stream"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let restore = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/roots/{root_id}"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"strm_allowed_hosts": ["nas.local"]})),
        )
        .await;
    assert_eq!(restore.status, StatusCode::OK);

    // 自定义 markers 透传到 PlaybackInfo。
    let markers = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/items/{inception_id}/markers"),
            Auth::Bearer(&session.access_token),
            Some(&json!({
                "intro_start_ms": 5_000,
                "intro_end_ms": 65_000,
                "credits_start_ms": 115_000
            })),
        )
        .await;
    assert_eq!(
        markers.status,
        StatusCode::OK,
        "markers: {}",
        markers.text()
    );
    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{inception_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(info["IntroStart"], 50_000_000_i64);
    assert_eq!(info["IntroEnd"], 650_000_000_i64);
    assert_eq!(info["CreditsStart"], 1_150_000_000_i64);
    assert_eq!(info["MediaSources"][0]["IntroStart"], 50_000_000_i64);
    // 部分更新保持其他槽位。
    let partial = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/items/{inception_id}/markers"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"intro_end_ms": 70_000})),
        )
        .await;
    assert_eq!(partial.status, StatusCode::OK);
    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{inception_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(info["IntroStart"], 50_000_000_i64);
    assert_eq!(info["IntroEnd"], 700_000_000_i64);
    assert_eq!(info["CreditsStart"], 1_150_000_000_i64);

    // 根目录删除级联清理条目。
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/library/roots/{root_id}"),
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Counts"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.json()["ItemCount"], 0);
}

#[tokio::test]
async fn tv_music_scan_shows_queries_and_audio_endpoints() {
    let (app, session) = setup_app("phase8-tv-music").await;
    let media = TempDir::new("phase8-tv-music-media");
    let tv_root = media.path.join("tv");
    let show_dir = tv_root.join("My Show");
    let season_dir = show_dir.join("Season 01");
    std::fs::create_dir_all(&season_dir).expect("season dir");
    std::fs::write(
        show_dir.join("tvshow.nfo"),
        "<tvshow><title>My Show</title><year>2022</year><plot>Show plot</plot><tmdbid>1</tmdbid><tmdbid>777</tmdbid></tvshow>",
    )
    .expect("tvshow nfo");
    let episode_path = season_dir.join("My Show S01E01.mkv");
    std::fs::write(&episode_path, build_mkv_fixture()).expect("episode write");
    std::fs::write(
        season_dir.join("My Show S01E01.nfo"),
        "<episodedetails><title>Pilot</title><season>1</season><episode>1</episode><plot>Episode plot</plot></episodedetails>",
    )
    .expect("episode nfo");
    std::fs::write(show_dir.join("poster.jpg"), JPEG_BYTES).expect("show poster");

    let music_root = media.path.join("music");
    let album_dir = music_root.join("Artist").join("Album");
    std::fs::create_dir_all(&album_dir).expect("album dir");
    std::fs::write(album_dir.join("01 Track.wav"), build_wav_fixture()).expect("wav write");
    std::fs::write(album_dir.join("cover.jpg"), JPEG_BYTES).expect("cover write");

    let tv_id = create_root(
        &app,
        &session,
        json!({
            "name": "TV",
            "kind": "tvshows",
            "path": tv_root.to_string_lossy()
        }),
    )
    .await;
    let tv_stats = scan_root(&app, &session, tv_id).await;
    assert_eq!(tv_stats["files_seen"], 1, "tv stats: {tv_stats}");
    assert_eq!(tv_stats["items_added"], 3, "tv stats: {tv_stats}");
    assert_eq!(tv_stats["errors"], 0, "tv stats: {tv_stats}");

    let music_id = create_root(
        &app,
        &session,
        json!({
            "name": "Music",
            "kind": "music",
            "path": music_root.to_string_lossy()
        }),
    )
    .await;
    let music_stats = scan_root(&app, &session, music_id).await;
    assert_eq!(music_stats["files_seen"], 1, "music stats: {music_stats}");
    assert_eq!(music_stats["items_added"], 2, "music stats: {music_stats}");
    assert_eq!(music_stats["errors"], 0, "music stats: {music_stats}");

    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;

    // 剧集层级与 Shows 端点。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={tv_id}&Recursive=true&IncludeItemTypes=Series,Season,Episode"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let body = response.json();
    let items = body["Items"].as_array().expect("tv items");
    assert_eq!(items.len(), 3, "tv items: {body}");
    let series = items
        .iter()
        .find(|item| item["Type"] == "Series")
        .expect("series item");
    assert_eq!(series["Name"], "My Show");
    assert_eq!(series["ProductionYear"], 2022);
    assert_eq!(series["Overview"], "Show plot");
    let series_id = series["Id"].as_str().expect("series id").to_owned();
    let season = items
        .iter()
        .find(|item| item["Type"] == "Season")
        .expect("season item");
    assert_eq!(season["Name"], "Season 1");
    assert_eq!(season["IndexNumber"], 1);
    let episode = items
        .iter()
        .find(|item| item["Type"] == "Episode")
        .expect("episode item");
    assert_eq!(episode["Name"], "Pilot");
    assert_eq!(episode["IndexNumber"], 1);
    assert_eq!(episode["ParentIndexNumber"], 1);
    assert_eq!(episode["SeriesName"], "My Show");
    assert_eq!(episode["SeriesId"], series_id.as_str());
    assert_eq!(episode["Overview"], "Episode plot");

    let response = send(
        &router,
        Method::GET,
        &format!("/Shows/{series_id}/Seasons"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let seasons = response.json();
    assert_eq!(seasons["TotalRecordCount"], 1);
    assert_eq!(seasons["Items"][0]["Name"], "Season 1");
    let response = send(
        &router,
        Method::GET,
        &format!("/Shows/{series_id}/Episodes"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let episodes = response.json();
    assert_eq!(episodes["TotalRecordCount"], 1);
    assert_eq!(episodes["Items"][0]["Name"], "Pilot");
    let response = send(
        &router,
        Method::GET,
        &format!("/emby/Shows/{series_id}/Episodes"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        "/Shows/999999/Episodes",
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // 音乐库：Album + Audio，Counts 与 AlbumArtists。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={music_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await;
    let body = response.json();
    let music_items = body["Items"].as_array().expect("music items");
    assert_eq!(music_items.len(), 2, "music items: {body}");
    let album = music_items
        .iter()
        .find(|item| item["Type"] == "MusicAlbum")
        .expect("album item");
    let audio = music_items
        .iter()
        .find(|item| item["Type"] == "Audio")
        .expect("audio item");
    let audio_id = audio["Id"].as_str().expect("audio id").to_owned();
    assert_eq!(audio["ParentId"], album["Id"].as_str().expect("album id"));
    assert_eq!(audio["MediaType"], "Audio");
    assert_eq!(album["IsFolder"], true);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Counts"),
        &token,
        &[],
        None,
    )
    .await;
    let counts = response.json();
    assert_eq!(counts["SeriesCount"], 1);
    assert_eq!(counts["SeasonCount"], 1);
    assert_eq!(counts["EpisodeCount"], 1);
    assert_eq!(counts["AlbumCount"], 1);
    assert_eq!(counts["SongCount"], 1);
    assert_eq!(counts["ArtistCount"], 0);
    let response = send(
        &router,
        Method::GET,
        "/Artists/AlbumArtists",
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json()["TotalRecordCount"], 0);

    // Audio 流（Range）与 PlaybackInfo DirectStreamUrl。
    let wav_bytes = build_wav_fixture();
    let response = send(
        &router,
        Method::GET,
        &format!("/Audio/{audio_id}/stream"),
        &token,
        &[("Range", "bytes=0-3")],
        None,
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::PARTIAL_CONTENT,
        "audio: {}",
        response.text()
    );
    assert_eq!(response.bytes, b"RIFF");
    let response = send(
        &router,
        Method::GET,
        &format!("/Audio/{audio_id}/universal"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.bytes.len(), wav_bytes.len());
    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{audio_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(info["MediaSources"][0]["SupportsDirectPlay"], true);
    assert!(
        info["MediaSources"][0]["DirectStreamUrl"]
            .as_str()
            .is_some_and(|url| url.contains(&format!("/Audio/{audio_id}/stream")))
    );
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{audio_id}/Images/Primary"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.bytes, JPEG_BYTES);
}

#[tokio::test]
async fn playback_progress_resume_and_played_items() {
    let (app, session) = setup_app("phase8-progress").await;
    let fixture = build_movie_fixture("phase8-progress-media");
    let root_id = setup_movie_library(&app, &session, &fixture).await;
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;

    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true&IncludeItemTypes=Movie&SearchTerm=Inception"),
        &token,
        &[],
        None,
    )
    .await;
    let item_id = response.json()["Items"][0]["Id"]
        .as_str()
        .expect("item id")
        .to_owned();

    // Capabilities 与 Playing/Progress 上报。
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Capabilities/Full",
        &token,
        &[],
        Some(&json!({"PlayableMediaTypes": ["Video"], "SupportedCommands": []})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing",
        &token,
        &[],
        Some(
            &json!({"ItemId": item_id, "PositionTicks": 12_345_678_i64, "PlaySessionId": "sess-1"}),
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let response = send(
        &router,
        Method::POST,
        "/emby/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&json!({"ItemId": item_id.parse::<i64>().expect("numeric id"), "PositionTicks": 23_456_789_i64})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);

    // Resume 与 UserData。
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Resume"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let resume = response.json();
    assert_eq!(resume["TotalRecordCount"], 1, "resume: {resume}");
    assert_eq!(resume["Items"][0]["Id"], item_id.as_str());
    assert_eq!(
        resume["Items"][0]["UserData"]["PlaybackPositionTicks"],
        23_456_789_i64
    );
    assert_eq!(resume["Items"][0]["UserData"]["Played"], false);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/{item_id}"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(
        response.json()["UserData"]["PlaybackPositionTicks"],
        23_456_789_i64
    );

    // PlayedItems 标记 / 取消。
    let response = send(
        &router,
        Method::POST,
        &format!("/Users/{uid}/PlayedItems/{item_id}"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "mark played: {}",
        response.text()
    );
    let data = response.json();
    assert_eq!(data["Played"], true);
    assert_eq!(data["PlayCount"], 1);
    assert_eq!(data["PlaybackPositionTicks"], 0);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Resume"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.json()["TotalRecordCount"], 0);
    let response = send(
        &router,
        Method::DELETE,
        &format!("/Users/{uid}/PlayedItems/{item_id}"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let data = response.json();
    assert_eq!(data["Played"], false);
    assert_eq!(data["PlayCount"], 1);

    // Stopped：未到 90% 保留进度；到达 90% 自动标记已播放。
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Stopped",
        &token,
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 1_000_i64})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Resume"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.json()["TotalRecordCount"], 1);
    assert_eq!(
        response.json()["Items"][0]["UserData"]["PlaybackPositionTicks"],
        1_000_i64
    );
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Stopped",
        &token,
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 1_150_000_000_i64})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/Resume"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.json()["TotalRecordCount"], 0);
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items/{item_id}"),
        &token,
        &[],
        None,
    )
    .await;
    let data = response.json();
    assert_eq!(data["UserData"]["Played"], true);
    assert_eq!(data["UserData"]["PlayCount"], 2);

    // 跨用户 PlayedItems 越权 => 403；未知条目 => 404。
    let created = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&session.access_token),
            Some(&json!({"name": "bob", "password": BOB_PW})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let (bob_token, _) = emby_login(&router, "bob", BOB_PW).await;
    let response = send(
        &router,
        Method::POST,
        &format!("/Users/{uid}/PlayedItems/{item_id}"),
        &bob_token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = send(
        &router,
        Method::POST,
        &format!("/Users/{uid}/PlayedItems/999999"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    // 未认证的进度上报 => 401。
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing",
        "",
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 1})),
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn paused_emby_progress_lets_session_expire_and_resume_registers() {
    let (app, session) = setup_app("phase8-paused-progress").await;
    let fixture = build_movie_fixture("phase8-paused-progress-media");
    let root_id = setup_movie_library(&app, &session, &fixture).await;
    let tracker = PlaybackSessionTracker::with_limits(Duration::from_secs(2), 16);
    let mut emby_state = omni_server_build_state(&app);
    emby_state.playback_sessions = Some(Arc::new(tracker.clone()));
    let router = omni_emby::build_emby_router(emby_state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let response = send(
        &router,
        Method::GET,
        &format!(
            "/Users/{uid}/Items?ParentId={root_id}&Recursive=true&IncludeItemTypes=Movie&SearchTerm=Inception"
        ),
        &token,
        &[],
        None,
    )
    .await;
    let item_id = response.json()["Items"][0]["Id"]
        .as_str()
        .expect("item id")
        .to_owned();
    let numeric_id = item_id.parse::<i64>().expect("numeric item id");

    // 播放上报登记会话；把会话老化到只剩 1 秒后，暂停上报既不结束也不续期。
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing",
        &token,
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 1_000})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1, "playing report registers a session");
    let aged_at = Instant::now();
    tracker.clear();
    tracker.report_at(
        snapshot[0].session_key.clone(),
        snapshot[0].client_ip,
        snapshot[0].bitrate_bps,
        aged_at
            .checked_sub(Duration::from_secs(1))
            .expect("monotonic clock is older than one second"),
    );
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 2_000, "IsPaused": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(
        tracker.snapshot_at(aged_at).len(),
        1,
        "paused progress must not end the active session"
    );
    assert!(
        tracker
            .snapshot_at(aged_at + Duration::from_millis(1_500))
            .is_empty(),
        "paused progress must not renew the active session"
    );
    let state = app
        .state
        .play_states
        .get(uid, numeric_id)
        .await
        .expect("play state read")
        .expect("paused progress saved");
    assert_eq!(
        state.position_ticks, 2_000,
        "paused progress must still save position"
    );

    // 会话已过期：暂停上报不得新建会话，进度仍写库。
    assert!(tracker.is_empty());
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 3_000, "IsPaused": true})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert!(
        tracker.is_empty(),
        "paused progress must not register a session"
    );
    let state = app
        .state
        .play_states
        .get(uid, numeric_id)
        .await
        .expect("play state read")
        .expect("paused progress saved");
    assert_eq!(state.position_ticks, 3_000);

    // 恢复播放后的第一次上报立刻重新登记。
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&json!({"ItemId": item_id, "PositionTicks": 4_000, "IsPaused": false})),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(
        tracker.len(),
        1,
        "resume progress must re-register the session"
    );

    // 缺省与 null 都按未暂停处理。
    for body in [
        json!({"ItemId": item_id, "PositionTicks": 5_000}),
        json!({"ItemId": item_id, "PositionTicks": 6_000, "IsPaused": null}),
        json!({"ItemId": item_id, "PositionTicks": 7_000, "IsPaused": "unrecognized"}),
    ] {
        tracker.clear();
        let response = send(
            &router,
            Method::POST,
            "/Sessions/Playing/Progress",
            &token,
            &[],
            Some(&body),
        )
        .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT);
        assert_eq!(
            tracker.len(),
            1,
            "missing/non-boolean IsPaused registers a playback session: {body}"
        );
    }

    let item_url = format!("/Users/{uid}/Items/{item_id}");
    let progress_item = send(&router, Method::GET, &item_url, &token, &[], None).await;
    assert_eq!(
        progress_item.json()["UserData"]["PlaybackPositionTicks"],
        7_000
    );

    let stopped_response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Stopped",
        &token,
        &[],
        Some(&json!({
            "ItemId": item_id, "PositionTicks": 12_345, "Played": false, "IsPaused": "stopped-flag"
        })),
    )
    .await;
    assert_eq!(stopped_response.status, StatusCode::NO_CONTENT);
    let stopped_item = send(&router, Method::GET, &item_url, &token, &[], None).await;
    assert_eq!(
        stopped_item.json()["UserData"]["PlaybackPositionTicks"],
        12_345
    );
}

#[tokio::test]
async fn emby_playback_reports_preserve_resume_position_and_complete_only_on_valid_ticks() {
    let (app, session) = setup_app("phase8-resume-position").await;
    let fixture = build_movie_fixture("phase8-resume-position-media");
    let root_id = create_root(
        &app,
        &session,
        json!({
            "name": "Resume Position",
            "kind": "movies",
            "path": fixture.root_path.to_string_lossy()
        }),
    )
    .await;
    let mut draft = NewLibraryItem::new(
        root_id,
        LibraryItemType::Movie,
        "Resume Position",
        fixture
            .root_path
            .join("Resume Position.mkv")
            .to_string_lossy(),
    );
    draft.duration_ticks = Some(600_000_000);
    let item_id = app
        .state
        .library
        .upsert_item(&draft)
        .await
        .expect("item")
        .id;
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;

    async fn read_state(app: &TestApp, uid: i64, item_id: i64) -> omni_storage::UserPlayState {
        app.state
            .play_states
            .get(uid, item_id)
            .await
            .expect("play state query")
            .expect("play state exists")
    }
    async fn seed(app: &TestApp, uid: i64, item_id: i64, position: i64) {
        app.state
            .play_states
            .set_played(uid, item_id, false)
            .await
            .expect("reset played");
        app.state
            .play_states
            .upsert_progress(uid, item_id, Some(position))
            .await
            .expect("seed position");
    }
    async fn age(app: &TestApp, uid: i64, item_id: i64) {
        sqlx::query(
            "UPDATE user_play_states SET last_played_at = 1, updated_at = 1 WHERE user_id = ? AND item_id = ?",
        )
        .bind(uid)
        .bind(item_id)
        .execute(app.state.db.pool())
        .await
        .expect("age play state");
    }
    async fn post(router: &Router, token: &str, path: &str, body: Value) -> HttpResponse {
        send(router, Method::POST, path, token, &[], Some(&body)).await
    }

    // 尚无记录时 Playing 缺少位置也会插入零状态并记录播放活动。
    let response = post(
        &router,
        &token,
        "/Sessions/Playing",
        json!({"ItemId": item_id}),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let state = read_state(&app, uid, item_id).await;
    assert_eq!(state.position_ticks, 0);
    assert!(!state.played);
    assert_eq!(state.play_count, 0);
    assert!(state.last_played_at.is_some());

    // Playing：缺失/null/负数/0 都不覆盖已有续播点；仅 >0 更新。
    for (label, ticks) in [
        ("missing", None),
        ("null", Some(Value::Null)),
        ("negative", Some(json!(-1))),
        ("zero", Some(json!(0))),
    ] {
        seed(&app, uid, item_id, 10_000).await;
        age(&app, uid, item_id).await;
        let mut body = json!({"ItemId": item_id});
        if let Some(ticks) = ticks {
            body["PositionTicks"] = ticks;
        }
        let response = post(&router, &token, "/Sessions/Playing", body).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "Playing {label}");
        let state = read_state(&app, uid, item_id).await;
        assert_eq!(state.position_ticks, 10_000, "Playing {label}");
        assert!(!state.played, "Playing {label}");
        assert_eq!(state.play_count, 0, "Playing {label}");
        assert!(
            state.last_played_at.is_some_and(|at| at > 1),
            "Playing {label} must update last_played_at"
        );
        assert!(
            state.updated_at > 1,
            "Playing {label} must update updated_at"
        );
    }
    let response = post(
        &router,
        &token,
        "/Sessions/Playing",
        json!({"ItemId": item_id, "PositionTicks": 20_000}),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert_eq!(read_state(&app, uid, item_id).await.position_ticks, 20_000);

    // Progress：缺失/null/负数保留；明确的 0 写 0。
    for (label, ticks, expected) in [
        ("missing", None, 10_000),
        ("null", Some(Value::Null), 10_000),
        ("negative", Some(json!(-1)), 10_000),
        ("zero", Some(json!(0)), 0),
    ] {
        seed(&app, uid, item_id, 10_000).await;
        let mut body = json!({"ItemId": item_id});
        if let Some(ticks) = ticks {
            body["PositionTicks"] = ticks;
        }
        let response = post(&router, &token, "/Sessions/Playing/Progress", body).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "Progress {label}");
        let state = read_state(&app, uid, item_id).await;
        assert_eq!(state.position_ticks, expected, "Progress {label}");
        assert!(!state.played, "Progress {label}");
    }

    // Stopped：缺失/null/负数保留且不自动完成；旧位置达到 95% 也不反推完成。
    for (label, ticks) in [
        ("missing", None),
        ("null", Some(Value::Null)),
        ("negative", Some(json!(-1))),
    ] {
        seed(&app, uid, item_id, 10_000).await;
        let mut body = json!({"ItemId": item_id});
        if let Some(ticks) = ticks {
            body["PositionTicks"] = ticks;
        }
        let response = post(&router, &token, "/Sessions/Playing/Stopped", body).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "Stopped {label}");
        let state = read_state(&app, uid, item_id).await;
        assert_eq!(state.position_ticks, 10_000, "Stopped {label}");
        assert!(!state.played, "Stopped {label}");
        assert_eq!(state.play_count, 0, "Stopped {label}");
    }
    seed(&app, uid, item_id, 570_000_000).await;
    let response = post(
        &router,
        &token,
        "/Sessions/Playing/Stopped",
        json!({"ItemId": item_id}),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let state = read_state(&app, uid, item_id).await;
    assert_eq!(state.position_ticks, 570_000_000);
    assert!(!state.played);
    assert_eq!(state.play_count, 0);

    // Stopped 明确 0 写 0。
    seed(&app, uid, item_id, 10_000).await;
    let response = post(
        &router,
        &token,
        "/Sessions/Playing/Stopped",
        json!({"ItemId": item_id, "PositionTicks": 0}),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let state = read_state(&app, uid, item_id).await;
    assert_eq!(state.position_ticks, 0);
    assert!(!state.played);

    // Stopped + Played:false：精确 90% 边界 540_000_000 过、539_999_999 留。
    for (position, played) in [(539_999_999, false), (540_000_000, true)] {
        seed(&app, uid, item_id, position).await;
        let before = read_state(&app, uid, item_id).await.play_count;
        let response = post(
            &router,
            &token,
            "/Sessions/Playing/Stopped",
            json!({"ItemId": item_id, "PositionTicks": position, "Played": false}),
        )
        .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{position}");
        let state = read_state(&app, uid, item_id).await;
        assert_eq!(state.played, played, "{position}");
        assert_eq!(
            state.position_ticks,
            if played { 0 } else { position },
            "{position}"
        );
        assert_eq!(state.play_count, before + i64::from(played), "{position}");
    }

    // Stopped + Played:true：无论是否携带位置都优先标已播并清零。
    for (label, ticks) in [("missing", None), ("present", Some(json!(123)))] {
        seed(&app, uid, item_id, 10_000).await;
        let before = read_state(&app, uid, item_id).await.play_count;
        let mut body = json!({"ItemId": item_id, "Played": true});
        if let Some(ticks) = ticks {
            body["PositionTicks"] = ticks;
        }
        let response = post(&router, &token, "/Sessions/Playing/Stopped", body).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{label}");
        let state = read_state(&app, uid, item_id).await;
        assert!(state.played, "{label}");
        assert_eq!(state.position_ticks, 0, "{label}");
        assert_eq!(state.play_count, before + 1, "{label}");
    }

    // Playing / Progress 上的 Played:true 必须被忽略。
    for (label, path, ticks, expected) in [
        ("Playing", "/Sessions/Playing", 20_000, 20_000),
        ("Progress", "/Sessions/Playing/Progress", 10_000, 10_000),
    ] {
        seed(&app, uid, item_id, 10_000).await;
        let before = read_state(&app, uid, item_id).await.play_count;
        let response = post(
            &router,
            &token,
            path,
            json!({"ItemId": item_id, "PositionTicks": ticks, "Played": true}),
        )
        .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{label}");
        let state = read_state(&app, uid, item_id).await;
        assert!(!state.played, "{label} must ignore Played");
        assert_eq!(state.position_ticks, expected, "{label}");
        assert_eq!(state.play_count, before, "{label}");
    }

    // Playing / Progress 即使位置达到 90% 也不自动完成。
    for (label, path) in [
        ("Playing", "/Sessions/Playing"),
        ("Progress", "/Sessions/Playing/Progress"),
    ] {
        seed(&app, uid, item_id, 10_000).await;
        let before = read_state(&app, uid, item_id).await.play_count;
        let response = post(
            &router,
            &token,
            path,
            json!({"ItemId": item_id, "PositionTicks": 540_000_000}),
        )
        .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{label}");
        let state = read_state(&app, uid, item_id).await;
        assert!(!state.played, "{label} must not auto-complete");
        assert_eq!(state.position_ticks, 540_000_000, "{label}");
        assert_eq!(state.play_count, before, "{label}");
    }

    // 非法 PositionTicks 类型/范围 => 400 且数据库不变。
    seed(&app, uid, item_id, 10_000).await;
    age(&app, uid, item_id).await;
    let snapshot = read_state(&app, uid, item_id).await;
    for path in [
        "/Sessions/Playing",
        "/Sessions/Playing/Progress",
        "/Sessions/Playing/Stopped",
    ] {
        for ticks in [
            json!("123"),
            json!(1.5),
            json!(9_223_372_036_854_775_808_u64),
        ] {
            let response = post(
                &router,
                &token,
                path,
                json!({"ItemId": item_id, "PositionTicks": ticks.clone()}),
            )
            .await;
            assert_eq!(response.status, StatusCode::BAD_REQUEST, "{path} {ticks}");
            assert_eq!(
                read_state(&app, uid, item_id).await,
                snapshot,
                "{path} {ticks}"
            );
        }
    }
}

#[tokio::test]
async fn audio_cover_reads_use_contained_handle_and_reject_symlink_replacement() {
    let (app, session) = setup_app("phase8-audio-cover").await;
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let media = TempDir::new("phase8-audio-cover-media");
    let root_path = media.path.join("music");
    let album_dir = root_path.join("Artist").join("Album");
    std::fs::create_dir_all(&album_dir).expect("album dir");
    let track = album_dir.join("track01.wav");
    std::fs::write(&track, build_wav_with_cover_fixture()).expect("wav write");
    let root_id = create_root(
        &app,
        &session,
        json!({
            "name": "Music Cover",
            "kind": "music",
            "path": root_path.to_string_lossy()
        }),
    )
    .await;
    let stats = scan_root(&app, &session, root_id).await;
    assert_eq!(stats["errors"], 0, "stats: {stats}");
    let body = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    let audio_id = body["Items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["Type"] == "Audio")
        .expect("audio item")["Id"]
        .as_str()
        .expect("audio id")
        .to_owned();
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{audio_id}/Images/Primary"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(header_text(&response, "content-type"), "image/jpeg");
    assert_eq!(response.bytes, JPEG_BYTES);

    #[cfg(unix)]
    {
        // 将已索引的音频文件替换为指向根目录外文件的 symlink：封面读取必须经
        // open_contained_handle 拒绝，而不是跟随链接读取外部字节。
        let outside = media.path.join("outside.wav");
        std::fs::write(&outside, build_wav_with_cover_fixture()).expect("outside write");
        std::fs::remove_file(&track).expect("remove track");
        std::os::unix::fs::symlink(&outside, &track).expect("symlink track");
        let response = send(
            &router,
            Method::GET,
            &format!("/Items/{audio_id}/Images/Primary"),
            &token,
            &[],
            None,
        )
        .await;
        assert!(
            matches!(
                response.status,
                StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
            ),
            "symlinked audio cover must not be served: {}",
            response.status
        );
    }
}

#[tokio::test]
async fn strm_validation_host_whitelist_and_disabled_roots() {
    let (app, session) = setup_app("phase8-strm").await;
    let media = TempDir::new("phase8-strm-media");
    let root_path = media.path.join("movies");
    std::fs::create_dir_all(&root_path).expect("root dir");
    std::fs::write(
        root_path.join("Good.strm"),
        "http://NAS.LOCAL:8080/media/good.mkv\n",
    )
    .expect("good strm");
    std::fs::write(
        root_path.join("WrongPort.strm"),
        "http://nas.local:8081/media/wrong.mkv\n",
    )
    .expect("wrong port strm");
    std::fs::write(
        root_path.join("V6.strm"),
        "http://[::1]:8080/media/v6.mkv\n",
    )
    .expect("v6 strm");
    std::fs::write(
        root_path.join("Userinfo.strm"),
        "https://user:pw@nas.local:8080/x.mkv\n",
    )
    .expect("userinfo strm");
    std::fs::write(
        root_path.join("Backslash.strm"),
        "https://nas.local\\@evil.example/x.mkv\n",
    )
    .expect("backslash strm");
    std::fs::write(root_path.join("Scheme.strm"), "file:///etc/passwd\n").expect("scheme strm");
    std::fs::write(root_path.join("Host.strm"), "http://evil.example/x.mkv\n").expect("host strm");
    std::fs::write(
        root_path.join("Multi.strm"),
        "http://nas.local/a.mkv\nhttp://nas.local/b.mkv\n",
    )
    .expect("multi strm");
    std::fs::write(
        root_path.join("Big.strm"),
        format!("http://nas.local/{}", "a".repeat(5000)),
    )
    .expect("big strm");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root_path.join("Good.strm"), root_path.join("Link.strm"))
            .expect("symlink strm");
    }
    // 未启用 .strm 的根目录完全忽略 .strm 文件（也不做任何联网探测）。
    let disabled_path = media.path.join("disabled");
    std::fs::create_dir_all(&disabled_path).expect("disabled dir");
    std::fs::write(
        disabled_path.join("Ignore.strm"),
        "http://nas.local/x.mkv\n",
    )
    .expect("ignore strm");

    let root_id = create_root(
        &app,
        &session,
        json!({
            "name": "Movies",
            "kind": "movies",
            "path": root_path.to_string_lossy(),
            "strm_enabled": true,
            "strm_allowed_hosts": ["NAS.LOCAL:8080", "[::1]:8080"]
        }),
    )
    .await;
    let stats = scan_root(&app, &session, root_id).await;
    assert_eq!(stats["files_seen"], 9, "stats: {stats}");
    assert_eq!(stats["items_added"], 2, "stats: {stats}");
    assert_eq!(stats["errors"], 7, "stats: {stats}");

    let disabled_id = create_root(
        &app,
        &session,
        json!({
            "name": "DisabledStrm",
            "kind": "movies",
            "path": disabled_path.to_string_lossy(),
            "strm_enabled": false
        }),
    )
    .await;
    let disabled_stats = scan_root(&app, &session, disabled_id).await;
    assert_eq!(disabled_stats["files_seen"], 0, "stats: {disabled_stats}");
    assert_eq!(disabled_stats["items_added"], 0, "stats: {disabled_stats}");

    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await;
    let body = response.json();
    let items = body["Items"].as_array().expect("items");
    assert_eq!(items.len(), 2, "body: {body}");
    let good_id = items
        .iter()
        .find(|item| item["Name"] == "Good")
        .and_then(|item| item["Id"].as_str())
        .expect("good id")
        .to_owned();
    let v6_id = items
        .iter()
        .find(|item| item["Name"] == "V6")
        .and_then(|item| item["Id"].as_str())
        .expect("v6 id")
        .to_owned();
    let raw_body = response.text();
    assert!(!raw_body.contains("nas.local"));
    assert!(!raw_body.contains("evil.example"));

    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{good_id}/stream"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "http://nas.local:8080/media/good.mkv"
    );
    assert_eq!(header_text(&response, "cache-control"), "private, no-store");
    assert_eq!(header_text(&response, "referrer-policy"), "no-referrer");
    assert_eq!(header_text(&response, "content-security-policy"), "");

    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{v6_id}/stream"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "http://[::1]:8080/media/v6.mkv"
    );

    // 删除 .strm 文件后重扫清理旧条目。
    std::fs::remove_file(root_path.join("Good.strm")).expect("remove good");
    let rescan = scan_root(&app, &session, root_id).await;
    assert_eq!(rescan["items_removed"], 1, "rescan: {rescan}");
    assert_eq!(rescan["items_added"], 0, "rescan: {rescan}");

    // 根目录校验：不存在/相对/UNC 路径被拒绝；重复路径 409；普通用户 403。
    let missing = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&session.access_token),
            Some(
                &json!({"name": "Bad", "kind": "movies", "path": "/definitely/not/here/omnipilot"}),
            ),
        )
        .await;
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
    let relative = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&session.access_token),
            Some(&json!({"name": "Bad", "kind": "movies", "path": "relative/path"})),
        )
        .await;
    assert_eq!(relative.status, StatusCode::UNPROCESSABLE_ENTITY);
    let duplicate = app
        .request(
            Method::POST,
            "/api/v1/library/roots",
            Auth::Bearer(&session.access_token),
            Some(&json!({"name": "Dup", "kind": "movies", "path": root_path.to_string_lossy()})),
        )
        .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);
    let unauthorized = app
        .request(Method::GET, "/api/v1/library/roots", Auth::None, None)
        .await;
    assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);
    let created = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&session.access_token),
            Some(&json!({"name": "carol", "password": BOB_PW})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let carol = app.login("carol", BOB_PW).await;
    let forbidden = app
        .request(
            Method::GET,
            "/api/v1/library/roots",
            Auth::Bearer(&carol.access_token),
            None,
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let size = u32::try_from(payload.len() + 8).unwrap_or(u32::MAX);
    out.extend(size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn mp4_trak(handler: &[u8; 4], entry: &[u8]) -> Vec<u8> {
    let mut mdhd = vec![0u8; 4];
    mdhd.extend(0_u32.to_be_bytes());
    mdhd.extend(0_u32.to_be_bytes());
    mdhd.extend(1_000_u32.to_be_bytes());
    mdhd.extend(60_000_u32.to_be_bytes());
    mdhd.extend([0x55, 0xC4, 0x00, 0x00]);
    let mut hdlr = vec![0u8; 8];
    hdlr.extend_from_slice(handler);
    hdlr.extend([0u8; 12]);
    hdlr.push(0);
    let mut stsd_payload = vec![0u8; 4];
    stsd_payload.extend(1_u32.to_be_bytes());
    stsd_payload.extend_from_slice(entry);
    let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd_payload));
    let minf = mp4_box(b"minf", &stbl);
    let mut mdia = Vec::new();
    mdia.extend(mp4_box(b"mdhd", &mdhd));
    mdia.extend(mp4_box(b"hdlr", &hdlr));
    mdia.extend(minf);
    let mut trak = Vec::new();
    trak.extend(mp4_box(b"tkhd", &[0u8; 8]));
    trak.extend(mp4_box(b"mdia", &mdia));
    mp4_box(b"trak", &trak)
}

/// 构造最小 MP4：60 秒、H.264 1280x720、AAC 双声道 48kHz、chpl 章节 Intro/Credits。
fn build_mp4_fixture() -> Vec<u8> {
    let mut moov = Vec::new();
    let mut mvhd = vec![0u8; 4];
    mvhd.extend(0_u32.to_be_bytes());
    mvhd.extend(0_u32.to_be_bytes());
    mvhd.extend(1_000_u32.to_be_bytes());
    mvhd.extend(60_000_u32.to_be_bytes());
    moov.extend(mp4_box(b"mvhd", &mvhd));

    let mut avc1_payload = vec![0u8; 16];
    avc1_payload.extend(1_280_u16.to_be_bytes());
    avc1_payload.extend(720_u16.to_be_bytes());
    avc1_payload.extend([0u8; 8]);
    moov.extend(mp4_trak(b"vide", &mp4_box(b"avc1", &avc1_payload)));

    let mut mp4a_payload = vec![0u8; 16];
    mp4a_payload.extend(2_u16.to_be_bytes());
    mp4a_payload.extend(16_u16.to_be_bytes());
    mp4a_payload.extend([0u8; 4]);
    mp4a_payload.extend((48_000_u32 << 16).to_be_bytes());
    moov.extend(mp4_trak(b"soun", &mp4_box(b"mp4a", &mp4a_payload)));

    let mut chpl_payload = vec![0u8; 4];
    chpl_payload.push(2);
    for (start, title) in [(0_u64, "Intro"), (500_000_000_u64, "Credits")] {
        chpl_payload.extend(start.to_be_bytes());
        chpl_payload.push(u8::try_from(title.len()).unwrap_or(0));
        chpl_payload.extend(title.as_bytes());
    }
    moov.extend(mp4_box(b"udta", &mp4_box(b"chpl", &chpl_payload)));
    let mut out = Vec::new();
    out.extend(mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41"));
    out.extend(mp4_box(b"moov", &moov));
    out
}

#[tokio::test]
async fn mp4_scan_playback_info_and_tmdb_image_whitelist() {
    let (app, session) = setup_app("phase8-mp4").await;
    let media = TempDir::new("phase8-mp4-media");
    let root_path = media.path.join("movies");
    let movie_dir = root_path.join("Arrival (2016)");
    std::fs::create_dir_all(&movie_dir).expect("movie dir");
    let mp4_bytes = build_mp4_fixture();
    let mp4_path = movie_dir.join("Arrival (2016).mp4");
    std::fs::write(&mp4_path, &mp4_bytes).expect("mp4 write");
    std::fs::write(
        movie_dir.join("Arrival (2016).nfo"),
        "<movie><title>Arrival</title><year>2016</year><plot>First contact</plot></movie>",
    )
    .expect("nfo write");
    let root_id = create_root(
        &app,
        &session,
        json!({"name": "Movies", "kind": "movies", "path": root_path.to_string_lossy()}),
    )
    .await;
    let stats = scan_root(&app, &session, root_id).await;
    assert_eq!(stats["files_seen"], 1, "stats: {stats}");
    assert_eq!(stats["items_added"], 1, "stats: {stats}");
    assert_eq!(stats["errors"], 0, "stats: {stats}");

    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await;
    let body = response.json();
    let item = &body["Items"][0];
    assert_eq!(item["Name"], "Arrival");
    assert_eq!(item["ProductionYear"], 2016);
    assert_eq!(item["Overview"], "First contact");
    assert_eq!(item["RunTimeTicks"], 600_000_000_i64);
    let item_id = item["Id"].as_str().expect("item id").to_owned();

    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{item_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    let source = &info["MediaSources"][0];
    assert_eq!(source["SupportsDirectPlay"], true);
    assert_eq!(source["SupportsTranscoding"], false);
    let streams = source["MediaStreams"].as_array().expect("streams");
    assert_eq!(streams.len(), 2, "streams: {streams:?}");
    let video = streams
        .iter()
        .find(|stream| stream["Type"] == "Video")
        .expect("video stream");
    assert_eq!(video["Codec"], "h264");
    assert_eq!(video["Width"], 1280);
    assert_eq!(video["Height"], 720);
    let audio = streams
        .iter()
        .find(|stream| stream["Type"] == "Audio")
        .expect("audio stream");
    assert_eq!(audio["Codec"], "aac");
    assert_eq!(audio["Channels"], 2);
    assert_eq!(audio["SampleRate"], 48_000);
    assert_eq!(info["IntroStart"], 0);
    assert_eq!(info["IntroEnd"], 500_000_000_i64);
    assert_eq!(info["CreditsStart"], 500_000_000_i64);

    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{item_id}/stream"),
        &token,
        &[("Range", "bytes=0-7")],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.bytes, mp4_bytes[..8]);

    // 远程图片仅允许 https://image.tmdb.org/ 302；任意其它 URL 一律 404。
    let mut allowed = NewLibraryItem::new(
        root_id,
        LibraryItemType::Movie,
        "TMDB OK",
        "/virtual/ok.mkv",
    );
    allowed.poster_url = Some("https://image.tmdb.org/t/p/w500/poster.jpg".to_owned());
    allowed.backdrop_url = Some("https://evil.example/poster.jpg".to_owned());
    let allowed_item = app
        .state
        .library
        .upsert_item(&allowed)
        .await
        .expect("upsert allowed");
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{}/Images/Primary", allowed_item.id),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "https://image.tmdb.org/t/p/w500/poster.jpg"
    );
    assert_eq!(header_text(&response, "cache-control"), "no-store");
    assert_eq!(header_text(&response, "referrer-policy"), "no-referrer");
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{}/Images/Backdrop", allowed_item.id),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // 存储了恶意 http(s) 非白名单地址也不得重定向。
    let mut blocked = NewLibraryItem::new(
        root_id,
        LibraryItemType::Movie,
        "TMDB Blocked",
        "/virtual/bad.mkv",
    );
    blocked.poster_url = Some("https://image.tmdb.org.evil.example/poster.jpg".to_owned());
    let blocked_item = app
        .state
        .library
        .upsert_item(&blocked)
        .await
        .expect("upsert blocked");
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{}/Images/Primary", blocked_item.id),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let _ = mp4_path;
}

#[tokio::test]
async fn emby_logout_revokes_current_session_and_caps_sessions_per_user() {
    let (app, _session) = setup_app("phase8-logout").await;
    let router = build_emby_app(&app.state);

    let (token_one, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let (token_two, uid_two) = emby_login(&router, "admin", ADMIN_PW).await;
    assert_eq!(uid, uid_two);

    // /Sessions/Logout 撤销当前 token，其它设备会话不受影响。
    let logout = send(
        &router,
        Method::POST,
        "/Sessions/Logout",
        &token_one,
        &[],
        None,
    )
    .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    let response = send(&router, Method::GET, "/Users/Me", &token_one, &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    let response = send(&router, Method::GET, "/Users/Me", &token_two, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);

    // /Users/{uid}/Logout 校验 ensure_self，且支持 /emby 前缀。
    let wrong_user = send(
        &router,
        Method::POST,
        &format!("/Users/{}/Logout", uid + 1),
        &token_two,
        &[],
        None,
    )
    .await;
    assert_eq!(wrong_user.status, StatusCode::FORBIDDEN);
    let logout = send(
        &router,
        Method::POST,
        &format!("/emby/Users/{uid}/Logout"),
        &token_two,
        &[],
        None,
    )
    .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    let response = send(&router, Method::GET, "/Users/Me", &token_two, &[], None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    let (prefixed_token, _) = emby_login(&router, "admin", ADMIN_PW).await;
    let logout = send(
        &router,
        Method::POST,
        "/emby/Sessions/Logout",
        &prefixed_token,
        &[],
        None,
    )
    .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        &prefixed_token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    // 单用户最多保留 32 个活跃会话：第 33 次登录后最旧会话被删除。
    let mut tokens = Vec::new();
    for _ in 0..33 {
        let (token, _) = emby_login(&router, "admin", ADMIN_PW).await;
        tokens.push(token);
    }
    let oldest = send(&router, Method::GET, "/Users/Me", &tokens[0], &[], None).await;
    assert_eq!(oldest.status, StatusCode::UNAUTHORIZED);
    let second = send(&router, Method::GET, "/Users/Me", &tokens[1], &[], None).await;
    assert_eq!(second.status, StatusCode::OK);
    let newest = send(&router, Method::GET, "/Users/Me", &tokens[32], &[], None).await;
    assert_eq!(newest.status, StatusCode::OK);
}

#[tokio::test]
async fn emby_explicit_auth_headers_fail_closed_without_query_fallback() {
    let (app, _session) = setup_app("phase8-auth-fail-closed").await;
    let router = build_emby_app(&app.state);
    let (token, _) = emby_login(&router, "admin", ADMIN_PW).await;
    let query_path = format!("/Users/Me?api_key={token}");

    // 显式认证头为空、非法 scheme、缺少 token、重复头 => 一律 401，绝不回退 ?api_key=。
    for (name, value) in [
        ("X-Emby-Token", ""),
        ("X-Emby-Token", "   "),
        ("Authorization", "Basic dXNlcjpwYXNz"),
        ("Authorization", "Bearer "),
        ("X-Emby-Authorization", "Token=\"x\""),
        ("X-MediaBrowser-Token", "   "),
    ] {
        let response = send(
            &router,
            Method::GET,
            &query_path,
            "",
            &[(name, value)],
            None,
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "header {name}: {value:?}"
        );
    }

    let response = send(
        &router,
        Method::GET,
        &query_path,
        "",
        &[
            ("X-Emby-Token", token.as_str()),
            ("X-Emby-Token", token.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "duplicate explicit auth header must fail closed"
    );

    // 非 UTF-8 显式认证头同样 401。
    let request = Request::builder()
        .method(Method::GET)
        .uri(&query_path)
        .header(
            "X-Emby-Token",
            axum::http::HeaderValue::from_bytes(b"Bearer \xff\xfe").expect("header bytes"),
        )
        .body(Body::empty())
        .expect("request builds");
    let mut request = request;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_001))));
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 仅信息头不提供令牌：可回退到 X-Emby-Token 或 ?api_key=；单独使用仍 401。
    let info_header = "MediaBrowser Client=\"x\"";
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        "",
        &[
            ("X-Emby-Authorization", info_header),
            ("X-Emby-Token", token.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        &query_path,
        "",
        &[("X-Emby-Authorization", info_header)],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        "",
        &[("X-Emby-Authorization", info_header)],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);

    // 合法 Bearer 可用；无显式头时 ?api_key= 回退仍可用。
    let bearer = format!("Bearer {token}");
    let response = send(
        &router,
        Method::GET,
        "/Users/Me",
        "",
        &[("Authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(&router, Method::GET, &query_path, "", &[], None).await;
    assert_eq!(response.status, StatusCode::OK);
}

#[tokio::test]
async fn progress_and_played_items_require_enabled_root_and_playable_item() {
    let (app, session) = setup_app("phase8-progress-guards").await;
    let media = TempDir::new("phase8-progress-media");
    let root_path = media.path.join("movies");
    std::fs::create_dir_all(&root_path).expect("root dir");
    let root_id = create_root(
        &app,
        &session,
        json!({"name": "Movies", "kind": "movies", "path": root_path.to_string_lossy()}),
    )
    .await;
    let movie_path = root_path.join("movie.mkv").to_string_lossy().into_owned();
    let series_path = root_path.join("series").to_string_lossy().into_owned();
    let movie = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            "Movie",
            &movie_path,
        ))
        .await
        .expect("movie item");
    let series = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::Series,
            "Series",
            &series_path,
        ))
        .await
        .expect("series item");

    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;

    let progress = json!({"ItemId": movie.id, "PositionTicks": 1_000});
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&progress),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let mark = format!("/Users/{uid}/PlayedItems/{}", movie.id);
    let response = send(&router, Method::POST, &mark, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(&router, Method::DELETE, &mark, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);

    // 非可播放类型（Series）一律 404。
    let series_progress = json!({"ItemId": series.id, "PositionTicks": 1_000});
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&series_progress),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let series_mark = format!("/Users/{uid}/PlayedItems/{}", series.id);
    let response = send(&router, Method::POST, &series_mark, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = send(&router, Method::DELETE, &series_mark, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);

    // 根目录禁用后，进度上报与已播放状态写入一律 404。
    let disabled = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/roots/{root_id}"),
            Auth::Bearer(&session.access_token),
            Some(&json!({"enabled": false})),
        )
        .await;
    assert_eq!(disabled.status, StatusCode::OK);
    let response = send(
        &router,
        Method::POST,
        "/Sessions/Playing/Progress",
        &token,
        &[],
        Some(&progress),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = send(&router, Method::POST, &mark, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let response = send(&router, Method::DELETE, &mark, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn file_read_semaphore_bounds_image_and_subtitle_reads() {
    let (app, session) = setup_app("phase8-file-limit").await;
    let fixture = build_movie_fixture("phase8-file-limit-media");
    let root_id = setup_movie_library(&app, &session, &fixture).await;
    let emby_state = omni_server_build_state(&app);
    let permits: Vec<_> = (0..omni_emby::MAX_CONCURRENT_FILE_READS)
        .map(|_| {
            emby_state
                .file_read_semaphore
                .clone()
                .try_acquire_owned()
                .expect("permit available")
        })
        .collect();
    let router = omni_emby::build_emby_router(emby_state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;

    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await;
    let body = response.json();
    let item_id = body["Items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["Name"] == "Inception")
        .and_then(|item| item["Id"].as_str())
        .expect("Inception id")
        .to_owned();
    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{item_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    let subtitle_index = info["MediaSources"][0]["MediaStreams"]
        .as_array()
        .expect("streams")
        .iter()
        .find(|stream| stream["IsExternal"] == true)
        .and_then(|stream| stream["Index"].as_i64())
        .expect("subtitle index");

    let subtitle_path =
        format!("/Videos/{item_id}/{item_id}/Subtitles/{subtitle_index}/Stream.ass");
    let response = send(&router, Method::GET, &subtitle_path, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    let image_path = format!("/Items/{item_id}/Images/Primary");
    let response = send(&router, Method::GET, &image_path, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);

    drop(permits);
    let response = send(&router, Method::GET, &image_path, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);
    let response = send(&router, Method::GET, &subtitle_path, &token, &[], None).await;
    assert_eq!(response.status, StatusCode::OK);
}

fn omni_server_build_state(app: &common::TestApp) -> omni_emby::EmbyState {
    omni_server::build_emby_state(&app.state)
}

/// 发送请求但不消费响应体，用于验证信号量许可在响应体存活期间持续持有。
async fn send_raw(
    router: &Router,
    method: Method,
    path: &str,
    token: &str,
) -> axum::http::Response<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if !token.is_empty() {
        builder = builder.header("x-emby-token", token);
    }
    let mut request = builder.body(Body::empty()).expect("request builds");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds")
}

#[tokio::test]
async fn response_body_permits_bound_image_subtitle_and_stream_until_dropped() {
    let (app, session) = setup_app("phase8-body-permits").await;
    let fixture = build_movie_fixture("phase8-body-permits-media");
    let root_id = setup_movie_library(&app, &session, &fixture).await;
    let emby_state = omni_server_build_state(&app)
        .with_file_read_semaphore(Arc::new(Semaphore::new(1)))
        .with_stream_semaphore(Arc::new(Semaphore::new(1)));
    let router = omni_emby::build_emby_router(emby_state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await;
    let body = response.json();
    let item_id = body["Items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["Name"] == "Inception")
        .and_then(|item| item["Id"].as_str())
        .expect("Inception id")
        .to_owned();
    let info = send(
        &router,
        Method::GET,
        &format!("/Items/{item_id}/PlaybackInfo"),
        &token,
        &[],
        None,
    )
    .await
    .json();
    let subtitle_index = info["MediaSources"][0]["MediaStreams"]
        .as_array()
        .expect("streams")
        .iter()
        .find(|stream| stream["IsExternal"] == true)
        .and_then(|stream| stream["Index"].as_i64())
        .expect("subtitle index");

    let image_path = format!("/Items/{item_id}/Images/Primary");
    let held = send_raw(&router, Method::GET, &image_path, &token).await;
    assert_eq!(held.status(), StatusCode::OK);
    let blocked = send(&router, Method::GET, &image_path, &token, &[], None).await;
    assert_eq!(
        blocked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "unread image body must keep the read permit"
    );
    drop(held);
    let released = send(&router, Method::GET, &image_path, &token, &[], None).await;
    assert_eq!(released.status, StatusCode::OK);

    let subtitle_path =
        format!("/Videos/{item_id}/{item_id}/Subtitles/{subtitle_index}/Stream.ass");
    let held = send_raw(&router, Method::GET, &subtitle_path, &token).await;
    assert_eq!(held.status(), StatusCode::OK);
    let blocked = send(&router, Method::GET, &subtitle_path, &token, &[], None).await;
    assert_eq!(
        blocked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "unread subtitle body must keep the read permit"
    );
    drop(held);
    let released = send(&router, Method::GET, &subtitle_path, &token, &[], None).await;
    assert_eq!(released.status, StatusCode::OK);

    let stream_path = format!("/Videos/{item_id}/stream");
    let held = send_raw(&router, Method::GET, &stream_path, &token).await;
    assert_eq!(held.status(), StatusCode::OK);
    let blocked = send(&router, Method::GET, &stream_path, &token, &[], None).await;
    assert_eq!(
        blocked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "live stream body must keep the stream permit"
    );
    drop(held);
    let released = send(&router, Method::GET, &stream_path, &token, &[], None).await;
    assert_eq!(released.status, StatusCode::OK);
}

#[tokio::test]
async fn show_episodes_and_batched_lookups_survive_above_1100_descendants() {
    let (app, _session) = setup_app("phase8-many-episodes").await;
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let root = app
        .state
        .library
        .create_root(&NewLibraryRoot {
            name: "TV Big".to_owned(),
            kind: LibraryRootKind::TvShows,
            path: "/tmp/phase8-many-episodes".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root");
    // 先插入一个占位条目，避免 series.id 与 root.id 同为 1 导致
    // `?ParentId=` 被误解析为根目录 ID。
    let _placeholder = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Placeholder",
            "/tmp/phase8-many-episodes/placeholder.mkv",
        ))
        .await
        .expect("placeholder");
    let series = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Series,
            "Big Show",
            "/tmp/phase8-many-episodes/Big Show",
        ))
        .await
        .expect("series");
    let mut season_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Season,
        "Season 1",
        "/tmp/phase8-many-episodes/Big Show/Season 1",
    );
    season_draft.parent_id = Some(series.id);
    season_draft.season_number = Some(1);
    let season = app
        .state
        .library
        .upsert_item(&season_draft)
        .await
        .expect("season");
    let mut ids = vec![series.id, season.id];
    for index in 0..1_150_i64 {
        let mut draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Episode,
            format!("Episode {index}"),
            format!("/tmp/phase8-many-episodes/Big Show/Season 1/E{index}.mkv"),
        );
        draft.parent_id = Some(season.id);
        draft.season_number = Some(1);
        draft.episode_number = Some(index);
        ids.push(
            app.state
                .library
                .upsert_item(&draft)
                .await
                .expect("episode")
                .id,
        );
    }

    // 批量按 ID 查询（>1100 个 ID）必须分块执行，不能触发 SQLite 变量上限。
    let fetched = app
        .state
        .library
        .get_items_by_ids(&ids)
        .await
        .expect("chunked batch lookup");
    assert_eq!(fetched.len(), 1_152);
    // 递归 list/count 使用单变量 CTE。
    let recursive_filter = LibraryItemFilter {
        root_ids: Some(vec![root.id]),
        parent_id: Some(series.id),
        recursive: true,
        item_types: vec![LibraryItemType::Episode],
        limit: Some(500),
        ..LibraryItemFilter::default()
    };
    assert_eq!(
        app.state
            .library
            .count_items(&recursive_filter)
            .await
            .expect("recursive count"),
        1_150
    );
    assert_eq!(
        app.state
            .library
            .list_items(&recursive_filter)
            .await
            .expect("recursive list")
            .len(),
        500
    );

    let response = send(
        &router,
        Method::GET,
        &format!("/Shows/{}/Episodes?Limit=500", series.id),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let body = response.json();
    assert_eq!(body["TotalRecordCount"], 1_150);
    assert_eq!(body["Items"].as_array().expect("items").len(), 500);

    let response = send(
        &router,
        Method::GET,
        &format!(
            "/Users/{uid}/Items?ParentId={}&Recursive=true&Limit=5000",
            series.id
        ),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let body = response.json();
    assert_eq!(body["TotalRecordCount"], 1_151);
    assert_eq!(body["Items"].as_array().expect("items").len(), 1_151);
}

#[tokio::test]
async fn show_seasons_and_episodes_honor_pagination_and_cap_absurd_limit() {
    let (app, _session) = setup_app("phase8-show-pagination").await;
    let router = build_emby_app(&app.state);
    let (token, _uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let root = app
        .state
        .library
        .create_root(&NewLibraryRoot {
            name: "TV".to_owned(),
            kind: LibraryRootKind::TvShows,
            path: "/tmp/phase8-show-pagination".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root");
    let series = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Series,
            "Show",
            "/tmp/phase8-show-pagination/Show",
        ))
        .await
        .expect("series");
    let mut season_ids = Vec::new();
    for index in 1..=520_i64 {
        let mut draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Season,
            format!("Season {index}"),
            format!("/tmp/phase8-show-pagination/Show/Season {index}"),
        );
        draft.parent_id = Some(series.id);
        draft.season_number = Some(index);
        let season_id = app
            .state
            .library
            .upsert_item(&draft)
            .await
            .expect("season")
            .id;
        season_ids.push(season_id);
        let mut episode = NewLibraryItem::new(
            root.id,
            LibraryItemType::Episode,
            format!("Base Episode {index}"),
            format!("/tmp/phase8-show-pagination/Show/Season {index}/base.mkv"),
        );
        episode.parent_id = Some(season_id);
        episode.season_number = Some(index);
        episode.episode_number = Some(1);
        app.state
            .library
            .upsert_item(&episode)
            .await
            .expect("base episode");
    }
    let page = send(
        &router,
        Method::GET,
        &format!("/Shows/{}/Seasons?StartIndex=10&Limit=5", series.id),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let body = page.json();
    assert_eq!(body["TotalRecordCount"], 520);
    assert_eq!(body["StartIndex"], 10);
    assert_eq!(body["Items"].as_array().expect("items").len(), 5);
    let capped = send(
        &router,
        Method::GET,
        &format!("/Shows/{}/Seasons?Limit=999999", series.id),
        &token,
        &[],
        None,
    )
    .await;
    let body = capped.json();
    assert_eq!(body["TotalRecordCount"], 520);
    assert_eq!(
        body["Items"].as_array().expect("items").len(),
        500,
        "Limit must be capped at 500"
    );

    let season_one = season_ids[0];
    for index in 1..=12_i64 {
        let mut draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Episode,
            format!("Episode {index}"),
            format!("/tmp/phase8-show-pagination/Show/Season 1/E{index}.mkv"),
        );
        draft.parent_id = Some(season_one);
        draft.season_number = Some(1);
        draft.episode_number = Some(index);
        app.state
            .library
            .upsert_item(&draft)
            .await
            .expect("episode");
    }
    let page = send(
        &router,
        Method::GET,
        &format!("/Shows/{}/Episodes?StartIndex=2&Limit=3", series.id),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    let body = page.json();
    assert_eq!(body["TotalRecordCount"], 532);
    assert_eq!(body["StartIndex"], 2);
    assert_eq!(body["Items"].as_array().expect("items").len(), 3);
    let capped = send(
        &router,
        Method::GET,
        &format!("/Shows/{}/Episodes?Limit=999999", series.id),
        &token,
        &[],
        None,
    )
    .await;
    let body = capped.json();
    assert_eq!(body["TotalRecordCount"], 532);
    assert_eq!(
        body["Items"].as_array().expect("items").len(),
        500,
        "Limit must be capped at 500"
    );
    let by_season = send(
        &router,
        Method::GET,
        &format!(
            "/Shows/{}/Episodes?SeasonId={season_one}&StartIndex=0&Limit=5",
            series.id
        ),
        &token,
        &[],
        None,
    )
    .await;
    let body = by_season.json();
    assert_eq!(body["TotalRecordCount"], 13);
    assert_eq!(body["Items"].as_array().expect("items").len(), 5);
}

#[tokio::test]
async fn season_id_from_disabled_root_returns_uniform_not_found() {
    let (app, session) = setup_app("phase8-season-oracle").await;
    let root = app
        .state
        .library
        .create_root(&NewLibraryRoot {
            name: "TV".to_owned(),
            kind: LibraryRootKind::TvShows,
            path: "/tmp/phase8-season-oracle".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root");
    let series = app
        .state
        .library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Series,
            "Show",
            "/tmp/phase8-season-oracle/Show",
        ))
        .await
        .expect("series");
    let mut season_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Season,
        "Season 1",
        "/tmp/phase8-season-oracle/Show/Season 1",
    );
    season_draft.parent_id = Some(series.id);
    season_draft.season_number = Some(1);
    let season = app
        .state
        .library
        .upsert_item(&season_draft)
        .await
        .expect("season");
    let mut episode_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Episode,
        "Episode 1",
        "/tmp/phase8-season-oracle/Show/Season 1/E01.mkv",
    );
    episode_draft.parent_id = Some(season.id);
    episode_draft.season_number = Some(1);
    episode_draft.episode_number = Some(1);
    app.state
        .library
        .upsert_item(&episode_draft)
        .await
        .expect("episode");
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let path = format!("/Users/{uid}/Items?SeasonId={}", season.id);
    let visible = send(&router, Method::GET, &path, &token, &[], None).await;
    assert_eq!(visible.status, StatusCode::OK);
    assert_eq!(visible.json()["TotalRecordCount"], 1);

    let disabled = app
        .request(
            Method::PATCH,
            &format!("/api/v1/library/roots/{}", root.id),
            Auth::Bearer(&session.access_token),
            Some(&json!({"enabled": false})),
        )
        .await;
    assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.text());
    let hidden = send(&router, Method::GET, &path, &token, &[], None).await;
    assert_eq!(
        hidden.status,
        StatusCode::NOT_FOUND,
        "SeasonId in a disabled root must be indistinguishable from missing"
    );
    let missing = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?SeasonId=999999"),
        &token,
        &[],
        None,
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

struct BlockingVerifyAuth {
    started: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl omni_emby::EmbyAuth for BlockingVerifyAuth {
    fn verify_password<'a>(
        &'a self,
        _password: String,
        _encoded_hash: String,
    ) -> Pin<Box<dyn Future<Output = Result<bool, omni_emby::EmbyError>> + Send + 'a>> {
        Box::pin(async move {
            self.started.add_permits(1);
            if let Ok(permit) = self.release.acquire().await {
                permit.forget();
            }
            Ok(false)
        })
    }

    fn dummy_verify<'a>(
        &'a self,
        _password: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), omni_emby::EmbyError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

fn login_request(username: &str, pw: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/Users/AuthenticateByName")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({"Username": username, "Pw": pw})).expect("body serializes"),
        ))
        .expect("request builds");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    request
}

#[tokio::test]
async fn dropped_emby_login_futures_release_in_flight_throttle_slots() {
    let (app, _session) = setup_app("phase8-login-guard-drop").await;
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let mut emby_state = omni_server_build_state(&app);
    emby_state.auth = Arc::new(BlockingVerifyAuth {
        started: started.clone(),
        release: release.clone(),
    });
    let throttle = emby_state.login_throttle.clone();
    let router = omni_emby::build_emby_router(emby_state);

    // 5 个并发登录进入密码校验并阻塞（模拟 Argon2 进行中）。
    let mut handles = Vec::new();
    for _ in 0..5 {
        let router = router.clone();
        handles.push(tokio::spawn(async move {
            let _ = router.oneshot(login_request("admin", "whatever")).await;
        }));
    }
    started
        .acquire_many(5)
        .await
        .expect("all five attempts entered verification")
        .forget();

    // 第 6 个并发尝试在验证开始前就被拒绝（in_flight 已占满 5 个名额）。
    let sixth = router
        .clone()
        .oneshot(login_request("admin", "whatever"))
        .await
        .expect("sixth responds");
    assert_eq!(sixth.status(), StatusCode::TOO_MANY_REQUESTS);

    // 客户端在 Argon2 期间断开：取消/丢弃全部 5 个 handler future。
    for handle in handles {
        handle.abort();
        let _ = handle.await;
    }
    // 未结算的 AttemptGuard 被 Drop 后必须立即归还 in_flight 名额。
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    for attempt in 0..5 {
        let guard = throttle.begin_attempt(ip, "admin").unwrap_or_else(|retry| {
            panic!("in-flight slot leaked after dropped login future (attempt {attempt}, retry {retry}s)")
        });
        drop(guard);
    }
}

#[tokio::test]
async fn concurrent_bad_logins_cannot_exceed_username_failure_limit() {
    let (app, _session) = setup_app("phase8-login-burst").await;
    let router = build_emby_app(&app.state);
    let mut handles = Vec::new();
    for _ in 0..18 {
        let router = router.clone();
        handles.push(tokio::spawn(async move {
            let payload = Body::from(
                serde_json::to_vec(&json!({"Username": "admin", "Pw": "wrong-password"}))
                    .expect("body serializes"),
            );
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/Users/AuthenticateByName")
                .header(CONTENT_TYPE, "application/json")
                .body(payload)
                .expect("request builds");
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
            router
                .oneshot(request)
                .await
                .expect("router responds")
                .status()
        }));
    }
    let mut unauthorized = 0_u32;
    let mut throttled = 0_u32;
    for handle in handles {
        match handle.await.expect("join") {
            StatusCode::UNAUTHORIZED => unauthorized += 1,
            StatusCode::TOO_MANY_REQUESTS => throttled += 1,
            other => panic!("unexpected status: {other}"),
        }
    }
    assert_eq!(
        unauthorized, 5,
        "only the 5 reserved attempts may reach password verification"
    );
    assert_eq!(throttled, 13);
}

#[cfg(unix)]
#[tokio::test]
async fn replacing_library_root_with_symlink_never_serves_outside_files() {
    let (app, session) = setup_app("phase8-root-symlink").await;
    let fixture = build_movie_fixture("phase8-root-symlink-media");
    let root_id = setup_movie_library(&app, &session, &fixture).await;
    let router = build_emby_app(&app.state);
    let (token, uid) = emby_login(&router, "admin", ADMIN_PW).await;
    let response = send(
        &router,
        Method::GET,
        &format!("/Users/{uid}/Items?ParentId={root_id}&Recursive=true"),
        &token,
        &[],
        None,
    )
    .await;
    let body = response.json();
    let item_id = body["Items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["Name"] == "Inception")
        .and_then(|item| item["Id"].as_str())
        .expect("Inception id")
        .to_owned();
    let root = app
        .state
        .library
        .get_root(root_id)
        .await
        .expect("root query")
        .expect("root exists");
    let root_path = std::path::PathBuf::from(&root.path);
    let parent = root_path.parent().expect("root parent").to_path_buf();
    let real_path = parent.join("movies-real");
    std::fs::rename(&root_path, &real_path).expect("rename real root");
    let outside = parent.join("outside");
    let outside_dir = outside.join("Inception (2010)");
    std::fs::create_dir_all(&outside_dir).expect("outside dir");
    std::fs::write(
        outside_dir.join("Inception (2010).mkv"),
        b"OUTSIDE-SECRET-BYTES",
    )
    .expect("outside media");
    std::os::unix::fs::symlink(&outside, &root_path).expect("root symlink swap");

    let response = send(
        &router,
        Method::GET,
        &format!("/Videos/{item_id}/stream"),
        &token,
        &[],
        None,
    )
    .await;
    assert!(
        matches!(
            response.status,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ),
        "symlinked root must be rejected, got {}",
        response.status
    );
    assert!(
        !response.text().contains("OUTSIDE-SECRET-BYTES"),
        "outside file bytes must never be served"
    );
    let response = send(
        &router,
        Method::GET,
        &format!("/Items/{item_id}/Images/Primary"),
        &token,
        &[],
        None,
    )
    .await;
    assert!(matches!(
        response.status,
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
    ));
}
