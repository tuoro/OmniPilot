//! 端到端冒烟测试：真实 SQLite + 真实文件 + 真实路由，覆盖主要协议路径。
//!
//! 与宿主集成测试互补：这里只使用公开 API 与本 crate 的依赖，不修改其它 crate。

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Response, StatusCode};
use md5::{Digest, Md5};
use omni_core::{PlaybackSessionTracker, TrustedProxies};
use omni_emby::{EmbyAuth, EmbyError, LoginThrottle};
use omni_storage::{
    CredentialVault, Database, LibraryItemType, LibraryRepo, LibraryRootKind, MediaStream,
    MediaStreamType, NewLibraryItem, NewLibraryRoot, NewUser, PlayStateRepo,
    SubsonicCredentialRepo, SubsonicStarRepo, UserRepo,
};
use omni_subsonic::{SubsonicState, build_subsonic_router};
use sha2::Sha256;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const API_KEY: &str = "opsub_alice_smoke_key";
const BOB_API_KEY: &str = "opsub_bob_smoke_key";
const APP_PASSWORD: &str = "app-secret-123";
const MAIN_PASSWORD: &str = "main-secret";
const MAIN_HASH: &str = "main-hash";
const SERVER_VERSION: &str = "9.9.9";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "omni-subsonic-smoke-{}-{label}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).expect("temp dir");
    TempDir(path)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn md5_hex(value: &str) -> String {
    let digest = Md5::digest(value.as_bytes());
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn hex_encode(value: &str) -> String {
    value.bytes().map(|byte| format!("{byte:02x}")).collect()
}

struct TestAuth;

impl EmbyAuth for TestAuth {
    fn verify_password<'a>(
        &'a self,
        password: String,
        encoded_hash: String,
    ) -> Pin<Box<dyn Future<Output = Result<bool, EmbyError>> + Send + 'a>> {
        Box::pin(async move { Ok(password == MAIN_PASSWORD && encoded_hash == MAIN_HASH) })
    }

    fn dummy_verify<'a>(
        &'a self,
        _password: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbyError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

struct Fixture {
    router: Router,
    state: SubsonicState,
    root_id: i64,
    album_id: i64,
    track1_id: i64,
    track2_id: i64,
    audiobook_track_id: i64,
    root_path: String,
    track1_bytes: Vec<u8>,
    track2_bytes: Vec<u8>,
    _database: Database,
    _dir: TempDir,
}

async fn setup() -> Fixture {
    setup_with_ttl(Duration::from_secs(90)).await
}

async fn setup_with_ttl(playback_ttl: Duration) -> Fixture {
    let dir = temp_dir("main");
    let media_root = dir.0.join("media");
    let album_dir = media_root.join("Artist").join("Album");
    std::fs::create_dir_all(&album_dir).expect("album dir");
    let track1_bytes = b"ID3-subsonic-track-one-0123456789".to_vec();
    let track2_bytes = b"ID3-subsonic-track-two-abcdefghijklmnopqrstuvwxyz".to_vec();
    std::fs::write(album_dir.join("01.mp3"), &track1_bytes).expect("track1");
    std::fs::write(album_dir.join("02.mp3"), &track2_bytes).expect("track2");
    // JPEG 魔数足够让 sniff_image_mime 识别。
    let cover_bytes = [
        0xff_u8, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00,
    ];
    std::fs::write(album_dir.join("cover.jpg"), cover_bytes).expect("cover");
    let audiobook_dir = dir.0.join("audiobooks");
    std::fs::create_dir_all(&audiobook_dir).expect("audiobook dir");
    let audiobook_bytes = b"ID3-audiobook-chapter".to_vec();
    std::fs::write(audiobook_dir.join("chapter.mp3"), &audiobook_bytes).expect("chapter");
    let disabled_dir = dir.0.join("disabled");
    std::fs::create_dir_all(&disabled_dir).expect("disabled dir");
    std::fs::write(disabled_dir.join("hidden.mp3"), b"ID3-hidden").expect("hidden");

    let media_root = std::fs::canonicalize(&media_root).expect("canonical media");
    let album_dir = std::fs::canonicalize(&album_dir).expect("canonical album");
    let audiobook_dir = std::fs::canonicalize(&audiobook_dir).expect("canonical audiobooks");
    let disabled_dir = std::fs::canonicalize(&disabled_dir).expect("canonical disabled");
    let root_path = media_root.to_string_lossy().into_owned();

    let database = Database::init(
        &format!("sqlite://{}", dir.0.join("smoke.sqlite").display()),
        1,
    )
    .await
    .expect("database");
    let pool = database.pool().clone();
    let vault = CredentialVault::generate().expect("vault");
    let users = UserRepo::new(pool.clone(), vault.clone());
    let library = LibraryRepo::new(pool.clone());
    let play_states = PlayStateRepo::new(pool.clone());
    let stars = SubsonicStarRepo::new(pool.clone());
    let credentials = SubsonicCredentialRepo::new(pool.clone(), vault);

    let alice = users
        .create(&NewUser {
            name: "alice".to_owned(),
            email: None,
            hashed_password: Some(MAIN_HASH.to_owned()),
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("alice");
    users
        .create(&NewUser {
            name: "bob".to_owned(),
            email: None,
            hashed_password: None,
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("bob");
    credentials
        .upsert(alice.id, &sha256_hex(API_KEY.as_bytes()), APP_PASSWORD)
        .await
        .expect("alice credentials");
    let bob = users
        .get_by_name("bob")
        .await
        .expect("query bob")
        .expect("bob");
    credentials
        .upsert(
            bob.id,
            &sha256_hex(BOB_API_KEY.as_bytes()),
            "bob-app-secret",
        )
        .await
        .expect("bob credentials");

    let root = library
        .create_root(&NewLibraryRoot {
            name: "Music".to_owned(),
            kind: LibraryRootKind::Music,
            path: root_path.clone(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root");
    let audiobook_root = library
        .create_root(&NewLibraryRoot {
            name: "Audiobooks".to_owned(),
            kind: LibraryRootKind::Audiobooks,
            path: audiobook_dir.to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("audiobook root");
    let disabled_root = library
        .create_root(&NewLibraryRoot {
            name: "Disabled".to_owned(),
            kind: LibraryRootKind::Music,
            path: disabled_dir.to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: false,
        })
        .await
        .expect("disabled root");

    let mut album_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::MusicAlbum,
        "Test Album",
        album_dir.to_string_lossy().into_owned(),
    );
    album_draft.artist = Some("Artist".to_owned());
    album_draft.album_artist = Some("Album Artist".to_owned());
    album_draft.genre = Some("Rock".to_owned());
    album_draft.year = Some(2020);
    let album = library.upsert_item(&album_draft).await.expect("album");

    let mut track1_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Audio,
        "First Track",
        album_dir.join("01.mp3").to_string_lossy().into_owned(),
    );
    track1_draft.parent_id = Some(album.id);
    track1_draft.season_number = Some(1);
    track1_draft.episode_number = Some(1);
    track1_draft.artist = Some("Track Artist".to_owned());
    track1_draft.album_artist = Some("Album Artist".to_owned());
    track1_draft.genre = Some("Rock".to_owned());
    track1_draft.year = Some(2020);
    track1_draft.container = Some("mp3".to_owned());
    track1_draft.file_size = Some(track1_bytes.len() as i64);
    track1_draft.duration_ticks = Some(180 * 10_000_000);
    track1_draft.bitrate_kbps = Some(320);
    let track1 = library.upsert_item(&track1_draft).await.expect("track1");

    let mut track2_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Audio,
        "Second Track",
        album_dir.join("02.mp3").to_string_lossy().into_owned(),
    );
    track2_draft.parent_id = Some(album.id);
    track2_draft.season_number = Some(1);
    track2_draft.episode_number = Some(2);
    track2_draft.artist = Some("Track Artist".to_owned());
    track2_draft.album_artist = Some("Album Artist".to_owned());
    track2_draft.genre = Some("Rock".to_owned());
    track2_draft.year = Some(2020);
    track2_draft.container = Some("mp3".to_owned());
    track2_draft.file_size = Some(track2_bytes.len() as i64);
    track2_draft.duration_ticks = Some(120 * 10_000_000);
    let track2 = library.upsert_item(&track2_draft).await.expect("track2");

    let mut audiobook_draft = NewLibraryItem::new(
        audiobook_root.id,
        LibraryItemType::Audio,
        "Chapter One",
        audiobook_dir
            .join("chapter.mp3")
            .to_string_lossy()
            .into_owned(),
    );
    audiobook_draft.container = Some("mp3".to_owned());
    audiobook_draft.file_size = Some(audiobook_bytes.len() as i64);
    let audiobook = library
        .upsert_item(&audiobook_draft)
        .await
        .expect("audiobook chapter");

    let mut disabled_draft = NewLibraryItem::new(
        disabled_root.id,
        LibraryItemType::MusicAlbum,
        "Hidden Album",
        disabled_dir.to_string_lossy().into_owned(),
    );
    disabled_draft.artist = Some("Disabled Artist".to_owned());
    library
        .upsert_item(&disabled_draft)
        .await
        .expect("disabled album");

    let state = SubsonicState::new(
        users,
        library,
        play_states,
        stars,
        credentials,
        Arc::new(TestAuth),
    )
    .with_server_version(SERVER_VERSION)
    .with_playback_sessions(PlaybackSessionTracker::with_limits(playback_ttl, 64));
    let router = build_subsonic_router(state.clone());
    Fixture {
        router,
        state,
        root_id: root.id,
        album_id: album.id,
        track1_id: track1.id,
        track2_id: track2.id,
        audiobook_track_id: audiobook.id,
        root_path,
        track1_bytes,
        track2_bytes,
        _database: database,
        _dir: dir,
    }
}

async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> Response<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let body = body.map_or_else(Body::empty, |value| Body::from(value.to_owned()));
    let mut request = builder.body(body).expect("request");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds")
}

async fn body_bytes(response: Response<Body>) -> Vec<u8> {
    to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec()
}

async fn get_json(router: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = send(router, Method::GET, uri, None, &[]).await;
    let status = response.status();
    let bytes = body_bytes(response).await;
    let json = match serde_json::from_slice(&bytes) {
        Ok(json) => json,
        Err(error) => panic!(
            "json body for {uri}: {error}: {}",
            String::from_utf8_lossy(&bytes)
        ),
    };
    (status, json)
}

async fn get_text(router: &Router, uri: &str) -> (StatusCode, String, String) {
    let response = send(router, Method::GET, uri, None, &[]).await;
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let text = String::from_utf8(body_bytes(response).await).expect("utf8 body");
    (status, content_type, text)
}

fn api(uri: &str) -> String {
    format!(
        "{uri}{}apiKey={API_KEY}&f=json",
        if uri.contains('?') { "&" } else { "?" }
    )
}

async fn send_with_peer(
    router: &Router,
    method: Method,
    uri: &str,
    peer: SocketAddr,
    xff: Option<&str>,
) -> Response<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = xff {
        builder = builder.header("x-forwarded-for", value);
    }
    let mut request = builder.body(Body::empty()).expect("request builds");
    request.extensions_mut().insert(ConnectInfo(peer));
    router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds")
}

fn fresh_router(state: &SubsonicState) -> Router {
    build_subsonic_router(
        state
            .clone()
            .with_login_throttle(Arc::new(LoginThrottle::new())),
    )
}

#[tokio::test]
async fn subsonic_smoke_covers_auth_endpoints_streaming_stars_and_covers() {
    let fixture = setup().await;
    let router = &fixture.router;

    // 1) ping JSON + envelope
    let (status, json) = get_json(router, &api("/rest/ping")).await;
    assert_eq!(status, StatusCode::OK);
    let root = &json["subsonic-response"];
    assert_eq!(root["status"], "ok");
    assert_eq!(root["version"], "1.16.1");
    assert_eq!(root["type"], "OmniPilot");
    assert_eq!(root["serverVersion"], SERVER_VERSION);
    assert_eq!(root["openSubsonic"], true);

    // 2) ping XML default + `.view`
    let (status, content_type, text) =
        get_text(router, &format!("/rest/ping.view?apiKey={API_KEY}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/xml; charset=utf-8");
    assert!(text.contains("<subsonic-response"));
    assert!(text.contains("xmlns=\"http://subsonic.org/rels\""));
    assert!(text.contains("status=\"ok\""));
    assert!(text.contains("serverVersion=\"9.9.9\""));

    // 3) auth: main password, enc:hex, app password, legacy MD5+salt
    for uri in [
        format!("/rest/ping?u=alice&p={MAIN_PASSWORD}&f=json"),
        format!(
            "/rest/ping?u=alice&p=enc:{}&f=json",
            hex_encode(APP_PASSWORD)
        ),
        format!("/rest/ping?u=alice&p={APP_PASSWORD}&f=json"),
        format!(
            "/rest/ping?u=alice&t={}&s=salt123&f=json",
            md5_hex(&format!("{APP_PASSWORD}salt123"))
        ),
    ] {
        let (status, json) = get_json(router, &uri).await;
        assert_eq!(status, StatusCode::OK, "uri={uri}");
        assert_eq!(json["subsonic-response"]["status"], "ok", "uri={uri}");
    }

    // 4) POST form body works
    let response = send(
        router,
        Method::POST,
        "/rest/ping?f=json",
        Some("u=alice&p=main-secret"),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    let status = response.status();
    let json: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).expect("json");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["subsonic-response"]["status"], "ok");

    // 5) metadata endpoints
    let (_, json) = get_json(router, &api("/rest/getOpenSubsonicExtensions")).await;
    assert_eq!(
        json["subsonic-response"]["openSubsonicExtensions"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(
        json["subsonic-response"]["openSubsonicExtensions"][0]["name"],
        "apiKeyAuthentication"
    );
    assert_eq!(
        json["subsonic-response"]["openSubsonicExtensions"][0]["versions"][0],
        1
    );
    let (_, json) = get_json(router, &api("/rest/getLicense")).await;
    assert_eq!(json["subsonic-response"]["license"]["valid"], true);

    let (_, json) = get_json(router, &api("/rest/getMusicFolders")).await;
    let folders = json["subsonic-response"]["musicFolders"]["musicFolder"]
        .as_array()
        .expect("folders");
    assert_eq!(folders.len(), 1, "only enabled Music roots");
    assert_eq!(folders[0]["id"], fixture.root_id);
    assert_eq!(folders[0]["name"], "Music");
    assert!(!json.to_string().contains(&fixture.root_path));

    let (_, json) = get_json(router, &api("/rest/getArtists")).await;
    let artists = json["subsonic-response"]["artists"]["index"]
        .as_array()
        .expect("index");
    let artist = artists
        .iter()
        .flat_map(|index| index["artist"].as_array().into_iter().flatten())
        .find(|artist| artist["name"] == "Album Artist")
        .expect("album artist");
    let artist_id = artist["id"].as_str().expect("artist id").to_owned();
    assert!(artist_id.starts_with("ar-"));
    assert_eq!(artist_id.len(), 19);
    assert_eq!(artist["albumCount"], 1);
    assert!(
        !json.to_string().contains("Disabled Artist"),
        "disabled root excluded"
    );

    let (_, json) = get_json(router, &api(&format!("/rest/getArtist?id={artist_id}"))).await;
    let artist = &json["subsonic-response"]["artist"];
    assert_eq!(artist["name"], "Album Artist");
    assert_eq!(artist["albumCount"], 1);
    assert_eq!(artist["album"].as_array().map(Vec::len), Some(1));
    assert_eq!(artist["album"][0]["id"], format!("al-{}", fixture.album_id));

    // 6) getAlbum: order, duration, relative path
    let (_, json) = get_json(
        router,
        &api(&format!("/rest/getAlbum?id=al-{}", fixture.album_id)),
    )
    .await;
    let album = &json["subsonic-response"]["album"];
    assert_eq!(album["name"], "Test Album");
    assert_eq!(album["artist"], "Album Artist");
    assert_eq!(album["songCount"], 2);
    assert_eq!(album["duration"], 300);
    assert_eq!(album["year"], 2020);
    assert_eq!(album["genre"], "Rock");
    let songs = album["song"].as_array().expect("songs");
    assert_eq!(songs.len(), 2);
    assert_eq!(songs[0]["title"], "First Track");
    assert_eq!(songs[1]["title"], "Second Track");
    assert_eq!(songs[0]["track"], 1);
    assert_eq!(songs[0]["discNumber"], 1);
    assert_eq!(songs[0]["path"], "Artist/Album/01.mp3");
    assert_eq!(songs[0]["contentType"], "audio/mpeg");
    assert_eq!(songs[0]["suffix"], "mp3");
    assert_eq!(songs[0]["bitRate"], 320);
    assert_eq!(songs[0]["duration"], 180);
    assert!(!json.to_string().contains(&fixture.root_path));

    // 7) getSong
    let (_, json) = get_json(
        router,
        &api(&format!("/rest/getSong?id=tr-{}", fixture.track1_id)),
    )
    .await;
    let song = &json["subsonic-response"]["song"];
    assert_eq!(song["id"], format!("tr-{}", fixture.track1_id));
    assert_eq!(song["parent"], format!("al-{}", fixture.album_id));
    assert_eq!(song["isDir"], false);
    assert_eq!(song["album"], "Test Album");
    assert_eq!(song["artist"], "Track Artist");
    assert_eq!(song["albumArtist"], "Album Artist");
    assert_eq!(song["size"], fixture.track1_bytes.len() as i64);
    assert_eq!(song["path"], "Artist/Album/01.mp3");
    assert!(song.get("starred").is_none());

    // 8) album lists, filters, search
    let (_, json) = get_json(router, &api("/rest/getAlbumList2?type=newest")).await;
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let (_, json) = get_json(
        router,
        &api("/rest/getAlbumList2?type=newest&fromYear=2021"),
    )
    .await;
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    let (_, json) = get_json(router, &api("/rest/getAlbumList2?type=random&size=500")).await;
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let (_, json) = get_json(router, &api("/rest/search3?query=first")).await;
    let result = &json["subsonic-response"]["searchResult3"];
    assert_eq!(result["song"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["song"][0]["title"], "First Track");
    assert_eq!(result["album"].as_array().map(Vec::len), Some(0));
    let (_, json) = get_json(router, &api("/rest/search3?query=")).await;
    let result = &json["subsonic-response"]["searchResult3"];
    assert_eq!(result["song"].as_array().map(Vec::len), Some(0));
    assert_eq!(result["album"].as_array().map(Vec::len), Some(0));
    assert_eq!(result["artist"].as_array().map(Vec::len), Some(0));

    // 9) scrobble → recent list
    let (_, json) = get_json(
        router,
        &api(&format!(
            "/rest/scrobble?id=tr-{}&submission=true",
            fixture.track2_id
        )),
    )
    .await;
    assert_eq!(json["subsonic-response"]["status"], "ok");
    let (_, json) = get_json(router, &api("/rest/getAlbumList2?type=recent")).await;
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"][0]["id"],
        format!("al-{}", fixture.album_id)
    );

    // 10) star / starred2 / user scoping / starred list
    let (_, json) = get_json(
        router,
        &api(&format!(
            "/rest/star?id=tr-{}&albumId=al-{}",
            fixture.track1_id, fixture.album_id
        )),
    )
    .await;
    assert_eq!(json["subsonic-response"]["status"], "ok");
    let (_, json) = get_json(
        router,
        &api(&format!("/rest/getSong?id=tr-{}", fixture.track1_id)),
    )
    .await;
    assert!(json["subsonic-response"]["song"]["starred"].is_string());
    let (_, json) = get_json(router, &api("/rest/getStarred2")).await;
    let starred = &json["subsonic-response"]["starred2"];
    assert_eq!(starred["song"].as_array().map(Vec::len), Some(1));
    assert_eq!(starred["album"].as_array().map(Vec::len), Some(1));
    let (_, json) = get_json(router, &api("/rest/getAlbumList2?type=starred")).await;
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    // bob 看不到 alice 的收藏
    let (_, json) = get_json(
        router,
        &format!("/rest/getStarred2?apiKey={BOB_API_KEY}&f=json"),
    )
    .await;
    let starred = &json["subsonic-response"]["starred2"];
    assert_eq!(starred["song"].as_array().map(Vec::len), Some(0));
    assert_eq!(starred["album"].as_array().map(Vec::len), Some(0));

    // 11) cover art + ETag 304
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id=al-{}", fixture.album_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=3600")
    );
    let etag = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("etag")
        .to_owned();
    let cover = body_bytes(response).await;
    assert_eq!(&cover[..3], &[0xff, 0xd8, 0xff]);
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id=al-{}", fixture.album_id)),
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert!(body_bytes(response).await.is_empty());

    // 12) stream / range / download / head
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/mpeg")
    );
    assert_eq!(body_bytes(response).await, fixture.track1_bytes);

    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track2_id)),
        None,
        &[("range", "bytes=0-3")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        body_bytes(response).await,
        fixture.track2_bytes[..4].to_vec()
    );

    let response = send(
        router,
        Method::GET,
        &api(&format!(
            "/rest/download?id=tr-{}&format=mp3&maxBitRate=64",
            fixture.track1_id
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok()),
        Some("attachment; filename=\"01.mp3\"")
    );
    assert_eq!(body_bytes(response).await, fixture.track1_bytes);

    let response = send(
        router,
        Method::HEAD,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_bytes(response).await.is_empty());

    // 13) audiobook root/item rejected for track endpoints
    for uri in [
        api(&format!(
            "/rest/getSong?id=tr-{}",
            fixture.audiobook_track_id
        )),
        api(&format!(
            "/rest/stream?id=tr-{}",
            fixture.audiobook_track_id
        )),
    ] {
        let (_, json) = get_json(router, &uri).await;
        assert_eq!(json["subsonic-response"]["error"]["code"], 70, "uri={uri}");
    }

    // 14) security/error paths with a fresh throttle
    let error_router = fresh_router(&fixture.state);
    let legacy_with_main = format!(
        "/rest/ping?u=alice&t={}&s=salt&f=json",
        md5_hex(&format!("{MAIN_PASSWORD}salt"))
    );
    let cases: Vec<(String, i64)> = vec![
        ("/rest/ping?u=alice&p=wrong&f=json".to_owned(), 40),
        ("/rest/ping?u=alice&t=00&s=salt&f=json".to_owned(), 40),
        ("/rest/ping?apiKey=bad-key&u=alice&f=json".to_owned(), 40),
        (legacy_with_main, 40),
        ("/rest/nope?apiKey=bad&f=json".to_owned(), 70),
        ("/rest/ping?apiKey=bad&size=1&size=2&f=json".to_owned(), 10),
    ];
    for (uri, code) in &cases {
        let (_, json) = get_json(&error_router, uri).await;
        assert_eq!(
            json["subsonic-response"]["error"]["code"].as_i64(),
            Some(*code),
            "uri={uri} body={json}"
        );
    }
    let (_, json) = get_json(&error_router, &api("/rest/getAlbum?id=al-999999")).await;
    assert_eq!(json["subsonic-response"]["error"]["code"], 70);
    let (_, json) = get_json(
        &error_router,
        &api(&format!(
            "/rest/getSong?id=tr-{}",
            fixture.audiobook_track_id
        )),
    )
    .await;
    assert_eq!(json["subsonic-response"]["error"]["code"], 70);
    let (_, json) = get_json(&error_router, &api("/rest/search3?query=x&songCount=-1")).await;
    assert_eq!(json["subsonic-response"]["error"]["code"], 10);

    // jsonp rejected without javascript content type
    let (status, content_type, text) = get_text(
        &error_router,
        &format!("/rest/ping?apiKey={API_KEY}&f=jsonp"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/xml; charset=utf-8");
    assert!(text.contains("code=\"10\""));

    // oversized POST body → error 10 (JSON from query string)
    let oversized = format!("u=alice&p={}", "a".repeat(70 * 1024));
    let response = send(
        &error_router,
        Method::POST,
        &format!("/rest/ping?apiKey={API_KEY}&f=json"),
        Some(&oversized),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    let json: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).expect("json");
    assert_eq!(json["subsonic-response"]["error"]["code"], 10);

    // 15) login throttle: five failures for alice then 429 + Retry-After
    let throttle_router = fresh_router(&fixture.state);
    for _ in 0..5 {
        let (_, json) = get_json(&throttle_router, "/rest/ping?u=alice&p=wrong&f=json").await;
        assert_eq!(json["subsonic-response"]["error"]["code"], 40);
    }
    let response = send(
        &throttle_router,
        Method::GET,
        "/rest/ping?u=alice&p=wrong&f=json",
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key("retry-after"));
    let json: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).expect("json");
    assert_eq!(json["subsonic-response"]["status"], "failed");
    assert_eq!(json["subsonic-response"]["error"]["code"], 0);
    assert_eq!(
        json["subsonic-response"]["error"]["message"],
        "Too many login attempts"
    );

    // 16) semaphore exhaustion → 429 envelope
    let busy_state = fixture
        .state
        .clone()
        .with_login_throttle(Arc::new(LoginThrottle::new()))
        .with_stream_semaphore(Arc::new(Semaphore::new(0)))
        .with_file_read_semaphore(Arc::new(Semaphore::new(0)));
    let busy_router = build_subsonic_router(busy_state);
    let response = send(
        &busy_router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let json: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).expect("json");
    assert_eq!(json["subsonic-response"]["status"], "failed");
    let response = send(
        &busy_router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id=al-{}", fixture.album_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    // 17) XML escaping of user-controlled metadata (album title with markup)
    let mut evil = NewLibraryItem::new(
        fixture.root_id,
        LibraryItemType::MusicAlbum,
        "<script>alert('x')</script> & \"quoted\"",
        Path::new(&fixture.root_path)
            .join("evil")
            .to_string_lossy()
            .into_owned(),
    );
    evil.artist = Some("Evil <Artist>".to_owned());
    fixture
        .state
        .library
        .upsert_item(&evil)
        .await
        .expect("evil album");
    let (_, _, text) = get_text(
        &fixture.router,
        &format!("/rest/getArtists?apiKey={API_KEY}"),
    )
    .await;
    assert!(!text.contains("<Artist>"));
    assert!(text.contains("Evil &lt;Artist&gt;"));
    let evil_artist_id = format!("ar-{}", &sha256_hex(b"Evil <Artist>")[..16]);
    let (_, _, text) = get_text(
        &fixture.router,
        &format!("/rest/getArtist?id={evil_artist_id}&apiKey={API_KEY}"),
    )
    .await;
    assert!(!text.contains("<script>"));
    assert!(
        text.contains("&lt;script&gt;alert(&apos;x&apos;)&lt;/script&gt; &amp; &quot;quoted&quot;")
    );
    let (_, json) = get_json(router, &api("/rest/getArtists")).await;
    assert!(json.to_string().contains("Evil <Artist>"));
}

#[tokio::test]
async fn album_genre_filter_is_case_insensitive_and_bounded() {
    let fixture = setup().await;
    let router = &fixture.router;

    // fixture 专辑 genre 为 "Rock"；查询大小写不敏感。
    for genre in ["Rock", "rock", "ROCK"] {
        let (_, json) = get_json(
            router,
            &api(&format!("/rest/getAlbumList2?type=newest&genre={genre}")),
        )
        .await;
        let albums = json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .expect("albums");
        assert_eq!(albums.len(), 1, "genre={genre}");
        assert_eq!(albums[0]["name"], "Test Album");
    }

    // 不匹配的 genre 返回空列表。
    let (_, json) = get_json(router, &api("/rest/getAlbumList2?type=newest&genre=jazz")).await;
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    // 257 字符 → 错误码 10；256 字符 → 正常空结果。
    let long = "g".repeat(257);
    let (_, json) = get_json(
        router,
        &api(&format!("/rest/getAlbumList2?type=newest&genre={long}")),
    )
    .await;
    assert_eq!(json["subsonic-response"]["error"]["code"], 10);
    assert_eq!(
        json["subsonic-response"]["error"]["message"],
        "Invalid parameter: genre"
    );

    let at_limit = "g".repeat(256);
    let (_, json) = get_json(
        router,
        &api(&format!("/rest/getAlbumList2?type=newest&genre={at_limit}")),
    )
    .await;
    assert_eq!(json["subsonic-response"]["status"], "ok");
    assert_eq!(
        json["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
}

#[tokio::test]
async fn too_many_parameters_are_rejected_before_auth_duplicate_and_endpoint_checks() {
    use std::fmt::Write as _;

    let fixture = setup().await;
    let router = fresh_router(&fixture.state);

    // 256 个额外参数 + u + p + 重复的 size×2 + f = 261 个：必须命中总数上限。
    let mut extra = String::new();
    for index in 0..256 {
        let _ = write!(&mut extra, "extra{index}=1&");
    }
    let uri = format!("/rest/ping?{extra}u=alice&p=wrong&size=1&size=2&f=json");
    for _ in 0..6 {
        let (status, json) = get_json(&router, &uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["subsonic-response"]["status"], "failed");
        assert_eq!(json["subsonic-response"]["error"]["code"], 10);
        assert_eq!(
            json["subsonic-response"]["error"]["message"],
            "Too many parameters"
        );
    }
    // 上限先于认证：上述 6 次错误凭据没有消耗限流名额，普通错误凭据仍返回 40 而非 429。
    let (_, json) = get_json(&router, "/rest/ping?u=alice&p=wrong&f=json").await;
    assert_eq!(json["subsonic-response"]["error"]["code"], 40);

    // 上限先于端点解析：未知端点 + 超限参数返回 10，而不是 70。
    let (_, json) = get_json(&router, &format!("/rest/nope?{extra}f=json")).await;
    assert_eq!(json["subsonic-response"]["error"]["code"], 10);
    assert_eq!(
        json["subsonic-response"]["error"]["message"],
        "Too many parameters"
    );

    // 恰好 256 个参数（含 apiKey 与 f）仍被接受。
    let mut at_limit = String::new();
    for index in 0..254 {
        let _ = write!(&mut at_limit, "extra{index}=1&");
    }
    let (_, json) = get_json(
        &router,
        &format!("/rest/ping?{at_limit}apiKey={API_KEY}&f=json"),
    )
    .await;
    assert_eq!(json["subsonic-response"]["status"], "ok");

    // POST 表单参数与 query 合计计数：query 2 个（apiKey + f）+ body 255 个 = 257 → 10。
    let mut body = String::new();
    for index in 0..255 {
        let _ = write!(&mut body, "extra{index}=1&");
    }
    let response = send(
        &router,
        Method::POST,
        &format!("/rest/ping?apiKey={API_KEY}&f=json"),
        Some(&body),
        &[("content-type", "application/x-www-form-urlencoded")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).expect("json");
    assert_eq!(json["subsonic-response"]["error"]["code"], 10);
    assert_eq!(
        json["subsonic-response"]["error"]["message"],
        "Too many parameters"
    );
}

#[tokio::test]
async fn cover_art_rejects_malformed_and_oversized_if_none_match() {
    let fixture = setup().await;
    let router = &fixture.router;
    let uri = api(&format!("/rest/getCoverArt?id=al-{}", fixture.album_id));

    let response = send(router, Method::GET, &uri, None, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_owned();

    // 合法命中仍返回 304。
    let response = send(
        router,
        Method::GET,
        &uri,
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

    // 旧的宽松逗号拆分曾把 `etag, garbage` 误判为命中；严格解析必须不返回 304。
    let malformed = format!("{etag}, garbage");
    let response = send(
        router,
        Method::GET,
        &uri,
        None,
        &[("if-none-match", malformed.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );

    // 超过共享解析器 4096 字节上限的列表即使以命中的 etag 开头也不得返回 304。
    let mut oversized = etag;
    while oversized.len() <= 4096 {
        oversized.push_str(", \"padding\"");
    }
    let response = send(
        router,
        Method::GET,
        &uri,
        None,
        &[("if-none-match", oversized.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

fn artist_id_for(name: &str) -> String {
    format!("ar-{}", &sha256_hex(name.as_bytes())[..16])
}

fn encode_query(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[allow(clippy::too_many_arguments)]
async fn seed_album(
    library: &LibraryRepo,
    root_id: i64,
    root_path: &Path,
    dir_name: &str,
    title: &str,
    album_artist: Option<&str>,
    artist: Option<&str>,
    year: Option<i64>,
    genre: Option<&str>,
) -> (i64, PathBuf) {
    let dir = root_path.join(dir_name);
    std::fs::create_dir_all(&dir).expect("album dir");
    let mut draft = NewLibraryItem::new(
        root_id,
        LibraryItemType::MusicAlbum,
        title,
        dir.to_string_lossy().into_owned(),
    );
    draft.album_artist = album_artist.map(str::to_owned);
    draft.artist = artist.map(str::to_owned);
    draft.year = year;
    draft.genre = genre.map(str::to_owned);
    let album = library.upsert_item(&draft).await.expect("seed album");
    (album.id, dir)
}

#[allow(clippy::too_many_arguments)]
async fn seed_song(
    library: &LibraryRepo,
    root_id: i64,
    album_id: i64,
    dir: &Path,
    file_name: &str,
    title: &str,
    artist: Option<&str>,
    duration_seconds: i64,
) -> i64 {
    let mut draft = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        title,
        dir.join(file_name).to_string_lossy().into_owned(),
    );
    draft.parent_id = Some(album_id);
    draft.artist = artist.map(str::to_owned);
    draft.duration_ticks = Some(duration_seconds * 10_000_000);
    library.upsert_item(&draft).await.expect("seed song").id
}

async fn album_list_names(router: &Router, query: &str) -> Vec<String> {
    let (_, json) = get_json(router, &api(&format!("/rest/getAlbumList2?{query}"))).await;
    assert_eq!(
        json["subsonic-response"]["status"], "ok",
        "getAlbumList2?{query}: {json}"
    );
    json["subsonic-response"]["albumList2"]["album"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|album| album["name"].as_str().expect("album name").to_owned())
        .collect()
}

async fn search_names(router: &Router, query: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let encoded = encode_query(query);
    let (_, json) = get_json(router, &api(&format!("/rest/search3?query={encoded}"))).await;
    assert_eq!(
        json["subsonic-response"]["status"], "ok",
        "search3?query={query}: {json}"
    );
    let result = &json["subsonic-response"]["searchResult3"];
    let names = |field: &str, key: &str| -> Vec<String> {
        result[field]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|node| node[key].as_str().expect(key).to_owned())
            .collect()
    };
    (
        names("artist", "name"),
        names("album", "name"),
        names("song", "title"),
    )
}

#[tokio::test]
async fn sql_backed_artists_albums_and_search_match_open_subsonic_semantics() {
    let fixture = setup().await;
    let router = &fixture.router;
    let library = &fixture.state.library;
    let alice_id = fixture
        .state
        .users
        .get_by_name("alice")
        .await
        .expect("users")
        .expect("alice")
        .id;
    let root_id = fixture.root_id;
    let root_path = PathBuf::from(&fixture.root_path);

    let (beta_id, beta_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "beta",
        "Beta Album",
        Some("Album Artist"),
        Some("Album Artist"),
        Some(2022),
        Some("Rock"),
    )
    .await;
    seed_song(
        library,
        root_id,
        beta_id,
        &beta_dir,
        "01.mp3",
        "Beta One",
        Some("Track Artist"),
        60,
    )
    .await;
    seed_song(
        library,
        root_id,
        beta_id,
        &beta_dir,
        "02.mp3",
        "Beta Two",
        Some("Track Artist"),
        30,
    )
    .await;

    let (zulu_id, zulu_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "zed/zulu",
        "Zulu Album",
        Some("Zed Artist"),
        Some("Zed Artist"),
        Some(2018),
        Some("Jazz"),
    )
    .await;
    let zulu_song_id = seed_song(
        library,
        root_id,
        zulu_id,
        &zulu_dir,
        "01.mp3",
        "Zulu Song",
        Some("Zulu Singer"),
        60,
    )
    .await;

    let (cjk_id, cjk_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "cjk",
        "中文专辑",
        Some("中文歌手"),
        Some("中文歌手"),
        Some(2021),
        Some("民谣"),
    )
    .await;
    seed_song(
        library,
        root_id,
        cjk_id,
        &cjk_dir,
        "01.mp3",
        "中文歌曲",
        Some("中文歌手"),
        90,
    )
    .await;

    let (unknown_id, unknown_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "unknown",
        "Unknown Album",
        None,
        None,
        Some(2019),
        None,
    )
    .await;
    seed_song(
        library,
        root_id,
        unknown_id,
        &unknown_dir,
        "01.mp3",
        "Mystery",
        None,
        10,
    )
    .await;

    let (percent_id, percent_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "percent",
        "100% Pure",
        Some("Weird_Artist"),
        Some("Weird_Artist"),
        Some(2023),
        Some("Pop"),
    )
    .await;
    seed_song(
        library,
        root_id,
        percent_id,
        &percent_dir,
        "01.mp3",
        "100% Song",
        Some("Weird_Artist"),
        20,
    )
    .await;

    // ---- getArtists: SQL GROUP BY 分组、计数、排序、禁用根隔离 ----
    let (_, json) = get_json(router, &api("/rest/getArtists")).await;
    let indexes = json["subsonic-response"]["artists"]["index"]
        .as_array()
        .expect("indexes");
    let index_names: Vec<&str> = indexes
        .iter()
        .map(|index| index["name"].as_str().expect("index name"))
        .collect();
    assert_eq!(index_names, ["A", "U", "W", "Z", "#"]);
    let flattened: Vec<(String, i64)> = indexes
        .iter()
        .flat_map(|index| {
            index["artist"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|artist| {
                    (
                        artist["name"].as_str().expect("artist name").to_owned(),
                        artist["albumCount"].as_i64().expect("albumCount"),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        flattened,
        vec![
            ("Album Artist".to_owned(), 2),
            ("Unknown Artist".to_owned(), 1),
            ("Weird_Artist".to_owned(), 1),
            ("Zed Artist".to_owned(), 1),
            ("中文歌手".to_owned(), 1),
        ]
    );
    assert!(!json.to_string().contains("Disabled Artist"));
    assert!(!json.to_string().contains("Hidden Album"));
    let album_artist_node = indexes
        .iter()
        .flat_map(|index| index["artist"].as_array().cloned().unwrap_or_default())
        .find(|artist| artist["name"] == "Album Artist")
        .expect("album artist node");
    assert_eq!(
        album_artist_node["id"],
        artist_id_for("Album Artist"),
        "artist id stays ar- + 16 hex"
    );

    // ---- getArtist: 仅查询该艺术家的专辑 + SQL 聚合 songCount/duration ----
    let (_, json) = get_json(
        router,
        &api(&format!(
            "/rest/getArtist?id={}",
            artist_id_for("Album Artist")
        )),
    )
    .await;
    let artist = &json["subsonic-response"]["artist"];
    assert_eq!(artist["name"], "Album Artist");
    assert_eq!(artist["albumCount"], 2);
    let artist_albums = artist["album"].as_array().expect("artist albums");
    let artist_album_names: Vec<&str> = artist_albums
        .iter()
        .map(|album| album["name"].as_str().expect("album name"))
        .collect();
    assert_eq!(artist_album_names, ["Beta Album", "Test Album"]);
    assert_eq!(artist_albums[0]["songCount"], 2);
    assert_eq!(artist_albums[0]["duration"], 90);
    assert_eq!(artist_albums[0]["artist"], "Album Artist");
    assert_eq!(artist_albums[0]["coverArt"], format!("al-{beta_id}"));
    assert_eq!(artist_albums[1]["songCount"], 2);
    assert_eq!(artist_albums[1]["duration"], 300);
    assert_eq!(artist_albums[1]["id"], format!("al-{}", fixture.album_id));

    let (_, json) = get_json(
        router,
        &api(&format!(
            "/rest/getArtist?id={}",
            artist_id_for("Unknown Artist")
        )),
    )
    .await;
    assert_eq!(
        json["subsonic-response"]["artist"]["name"],
        "Unknown Artist"
    );
    assert_eq!(
        json["subsonic-response"]["artist"]["album"][0]["name"],
        "Unknown Album"
    );
    assert_eq!(
        json["subsonic-response"]["artist"]["album"][0]["artist"],
        "Unknown Artist"
    );

    for hidden_artist in ["Disabled Artist", "Nobody At All"] {
        let (_, json) = get_json(
            router,
            &api(&format!(
                "/rest/getArtist?id={}",
                artist_id_for(hidden_artist)
            )),
        )
        .await;
        assert_eq!(json["subsonic-response"]["status"], "failed");
        assert_eq!(json["subsonic-response"]["error"]["code"], 70);
    }
    let (_, json) = get_json(router, &api("/rest/getArtist?id=al-1")).await;
    assert_eq!(json["subsonic-response"]["status"], "failed");
    assert_eq!(json["subsonic-response"]["error"]["code"], 70);

    // ---- getAlbumList2: 所有支持类型的 SQL 排序/过滤/分页 ----
    let all_names = vec![
        "100% Pure",
        "Beta Album",
        "Test Album",
        "Unknown Album",
        "Zulu Album",
        "中文专辑",
    ];
    assert_eq!(
        album_list_names(router, "type=alphabeticalByName&size=500").await,
        all_names
    );
    assert_eq!(
        album_list_names(router, "type=alphabeticalByName&size=3&offset=1").await,
        ["Beta Album", "Test Album", "Unknown Album"]
    );
    assert!(
        album_list_names(router, "type=alphabeticalByName&size=3&offset=99")
            .await
            .is_empty()
    );
    assert!(
        album_list_names(router, "type=alphabeticalByName&size=0")
            .await
            .is_empty()
    );
    assert_eq!(
        album_list_names(router, "type=alphabeticalByArtist&size=500").await,
        [
            "Beta Album",
            "Test Album",
            "Unknown Album",
            "100% Pure",
            "Zulu Album",
            "中文专辑"
        ]
    );
    assert_eq!(
        album_list_names(router, "type=newest&size=500").await,
        [
            "100% Pure",
            "Unknown Album",
            "中文专辑",
            "Zulu Album",
            "Beta Album",
            "Test Album"
        ]
    );
    assert_eq!(
        album_list_names(router, "type=newest&size=2").await,
        ["100% Pure", "Unknown Album"]
    );
    assert_eq!(
        album_list_names(
            router,
            "type=alphabeticalByName&fromYear=2021&toYear=2022&size=500"
        )
        .await,
        ["Beta Album", "中文专辑"]
    );
    assert_eq!(
        album_list_names(router, "type=alphabeticalByName&fromYear=2019&toYear=2020").await,
        ["Test Album", "Unknown Album"]
    );
    assert_eq!(
        album_list_names(router, "type=alphabeticalByName&toYear=2018").await,
        ["Zulu Album"]
    );
    assert_eq!(
        album_list_names(router, "type=alphabeticalByName&genre=rock").await,
        ["Beta Album", "Test Album"]
    );
    assert_eq!(
        album_list_names(router, "type=alphabeticalByName&genre=jazz").await,
        ["Zulu Album"]
    );
    assert_eq!(
        album_list_names(
            router,
            &format!("type=alphabeticalByName&genre={}", encode_query("民谣"))
        )
        .await,
        ["中文专辑"]
    );
    assert!(
        album_list_names(router, "type=alphabeticalByName&genre=metal")
            .await
            .is_empty()
    );

    // random: SQL ORDER BY RANDOM()，分页大小/去重/禁用根隔离。
    let random_names = album_list_names(router, "type=random&size=3").await;
    assert_eq!(random_names.len(), 3);
    let mut unique_random = random_names.clone();
    unique_random.sort();
    unique_random.dedup();
    assert_eq!(unique_random.len(), 3, "random page has distinct albums");
    assert!(
        random_names
            .iter()
            .all(|name| all_names.contains(&name.as_str())),
        "random page only contains enabled music albums: {random_names:?}"
    );

    // recent: 播放历史去重（歌曲 → 专辑），按最近播放时间倒序。
    fixture
        .state
        .play_states
        .set_played(alice_id, fixture.track2_id, true)
        .await
        .expect("play track2");
    fixture
        .state
        .play_states
        .set_played(alice_id, zulu_song_id, true)
        .await
        .expect("play zulu");
    fixture
        .state
        .play_states
        .set_played(alice_id, fixture.track1_id, true)
        .await
        .expect("play track1");
    assert_eq!(
        album_list_names(router, "type=recent&size=500").await,
        ["Test Album", "Zulu Album"]
    );
    assert_eq!(
        album_list_names(router, "type=recent&size=1&offset=1").await,
        ["Zulu Album"]
    );
    assert_eq!(
        album_list_names(router, "type=recent&genre=rock").await,
        ["Test Album"]
    );

    // starred: 收藏顺序去重（专辑 + 歌曲 → 专辑），分页。
    fixture
        .state
        .stars
        .star(alice_id, fixture.track1_id)
        .await
        .expect("star track1");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    fixture
        .state
        .stars
        .star(alice_id, zulu_id)
        .await
        .expect("star zulu album");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    fixture
        .state
        .stars
        .star(alice_id, zulu_song_id)
        .await
        .expect("star zulu song");
    assert_eq!(
        album_list_names(router, "type=starred&size=500").await,
        ["Zulu Album", "Test Album"]
    );
    assert_eq!(
        album_list_names(router, "type=starred&size=1&offset=1").await,
        ["Test Album"]
    );

    let (_, json) = get_json(router, &api("/rest/getAlbumList2?type=byYear")).await;
    assert_eq!(json["subsonic-response"]["status"], "failed");
    assert_eq!(json["subsonic-response"]["error"]["code"], 10);

    // ---- search3: SQL LIKE + ESCAPE + LIMIT/OFFSET，CJK 与大小写 ----
    assert_eq!(
        search_names(router, "中文").await,
        (
            vec!["中文歌手".to_owned()],
            vec!["中文专辑".to_owned()],
            vec!["中文歌曲".to_owned()]
        )
    );
    assert_eq!(
        search_names(router, "album artist").await,
        (
            vec!["Album Artist".to_owned()],
            vec!["Beta Album".to_owned(), "Test Album".to_owned()],
            vec![
                "Beta One".to_owned(),
                "Beta Two".to_owned(),
                "First Track".to_owned(),
                "Second Track".to_owned()
            ]
        )
    );
    let (_, json) = get_json(
        router,
        &api("/rest/search3?query=album%20artist&artistCount=1&albumCount=1&albumOffset=1&songCount=2&songOffset=1"),
    )
    .await;
    let result = &json["subsonic-response"]["searchResult3"];
    assert_eq!(result["artist"][0]["name"], "Album Artist");
    assert_eq!(result["album"].as_array().map(Vec::len), Some(1));
    assert_eq!(result["album"][0]["name"], "Test Album");
    let paged_songs: Vec<&str> = result["song"]
        .as_array()
        .expect("songs")
        .iter()
        .map(|song| song["title"].as_str().expect("song title"))
        .collect();
    assert_eq!(paged_songs, ["Beta Two", "First Track"]);

    assert_eq!(
        search_names(router, "zulu").await,
        (
            Vec::new(),
            vec!["Zulu Album".to_owned()],
            vec!["Zulu Song".to_owned()]
        )
    );
    assert_eq!(
        search_names(router, "ZULU").await,
        (
            Vec::new(),
            vec!["Zulu Album".to_owned()],
            vec!["Zulu Song".to_owned()]
        )
    );
    // LIKE 通配符必须被转义为字面量：`%` / `_` / `\` 不得匹配全部条目。
    assert_eq!(
        search_names(router, "%").await,
        (
            Vec::new(),
            vec!["100% Pure".to_owned()],
            vec!["100% Song".to_owned()]
        )
    );
    assert_eq!(
        search_names(router, "_").await,
        (
            vec!["Weird_Artist".to_owned()],
            vec!["100% Pure".to_owned()],
            vec!["100% Song".to_owned()]
        )
    );
    assert_eq!(
        search_names(router, "\\").await,
        (Vec::new(), Vec::new(), Vec::new())
    );
    assert_eq!(
        search_names(router, "hidden").await,
        (Vec::new(), Vec::new(), Vec::new())
    );
    assert_eq!(
        search_names(router, "disabled").await,
        (Vec::new(), Vec::new(), Vec::new())
    );
    assert_eq!(
        search_names(router, "chapter").await,
        (Vec::new(), Vec::new(), Vec::new())
    );

    // 歌曲搜索结果保留所属专辑与艺术家语义（SQL JOIN 回填）。
    let (_, json) = get_json(router, &api("/rest/search3?query=first%20track")).await;
    let song = &json["subsonic-response"]["searchResult3"]["song"][0];
    assert_eq!(song["title"], "First Track");
    assert_eq!(song["album"], "Test Album");
    assert_eq!(song["parent"], format!("al-{}", fixture.album_id));
    assert_eq!(song["artist"], "Track Artist");
    assert_eq!(song["path"], "Artist/Album/01.mp3");
}

#[tokio::test]
async fn artist_cover_art_is_sql_resolved_cached_and_auth_gated_before_cache() {
    let fixture = setup().await;
    let router = &fixture.router;
    let library = &fixture.state.library;
    let root_id = fixture.root_id;
    let root_path = PathBuf::from(&fixture.root_path);

    let (zulu_id, zulu_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "zed/zulu",
        "Zulu Album",
        Some("Zed Artist"),
        Some("Zed Artist"),
        Some(2018),
        Some("Jazz"),
    )
    .await;
    seed_song(
        library,
        root_id,
        zulu_id,
        &zulu_dir,
        "01.mp3",
        "Zulu Song",
        Some("Zulu Singer"),
        60,
    )
    .await;
    let cover_path = zulu_dir.join("cover.jpg");
    let cover_bytes = vec![
        0xff_u8, 0xd8, 0xff, 0xe0, b'A', b'R', b'C', b'O', b'V', b'E', b'R',
    ];
    std::fs::write(&cover_path, &cover_bytes).expect("write zulu cover");
    let artist_id = artist_id_for("Zed Artist");

    // 首次请求：SQL LIMIT 1 选中代表专辑，读取目录 cover.jpg 并写入缓存。
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        response
            .headers()
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        response
            .headers()
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok()),
        Some("sandbox")
    );
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_owned();
    assert_eq!(body_bytes(response).await, cover_bytes);

    // 文件未变化：缓存命中必须获取读取许可并复核元数据，命中计数递增后返回 304；
    // 复核只做轻量 metadata 检查，不读取完整文件、不解析音频标签、不重算 ETag。
    let hits_before = fixture.state.cover_cache.hits();
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert!(body_bytes(response).await.is_empty());
    assert_eq!(fixture.state.cover_cache.hits(), hits_before + 1);

    // 缓存命中同样需要 file_read_semaphore：许可耗尽时即使 If-None-Match 匹配也返回 429，
    // 绝不在未复核磁盘新鲜度的情况下返回 304。
    let busy_router = fresh_router(
        &fixture
            .state
            .clone()
            .with_file_read_semaphore(Arc::new(Semaphore::new(0))),
    );
    let response = send(
        &busy_router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    // 删除底层文件（数据库 updated_at 未变）：条件 GET 必须重新读取并返回 404，绝不返回陈旧 304。
    std::fs::remove_file(&cover_path).expect("remove cover");
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = body_bytes(response).await;
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("json error envelope");
    assert_eq!(
        json["subsonic-response"]["status"], "failed",
        "deleted cover must not return stale 304"
    );
    assert_eq!(json["subsonic-response"]["error"]["code"], 70);

    // 后续非条件请求也返回 404（陈旧缓存已清除）。
    let (_, json) = get_json(router, &api(&format!("/rest/getCoverArt?id={artist_id}"))).await;
    assert_eq!(json["subsonic-response"]["status"], "failed");
    assert_eq!(json["subsonic-response"]["error"]["code"], 70);

    // 重新写入新封面：即使数据库 updated_at 未变，条件 GET 也必须重算 ETag；
    // 旧 ETag 不再匹配 → 返回 200 + 新 ETag（绝不返回陈旧 304）。
    let new_cover_bytes = vec![
        0xff_u8, 0xd8, 0xff, 0xe0, b'N', b'E', b'W', b'C', b'O', b'V', b'E', b'R',
    ];
    std::fs::write(&cover_path, &new_cover_bytes).expect("rewrite cover");
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "replaced cover must return fresh 200"
    );
    let new_etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("new etag")
        .to_owned();
    assert_ne!(new_etag, etag);
    assert_eq!(body_bytes(response).await, new_cover_bytes);

    // 新 ETag 与新文件匹配：下一次条件 GET 返回 304。
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[("if-none-match", new_etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

    // 未认证请求即使带匹配的 If-None-Match 也必须在缓存查询之前被拒绝（错误码 40）。
    let response = send(
        router,
        Method::GET,
        &format!("/rest/getCoverArt?id={artist_id}&f=json"),
        None,
        &[("if-none-match", new_etag.as_str())],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = body_bytes(response).await;
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("json envelope");
    assert_eq!(json["subsonic-response"]["status"], "failed");
    assert_eq!(json["subsonic-response"]["error"]["code"], 40);

    // 禁用根中的艺术家在可见性校验阶段即被拒绝，绝不进入缓存/磁盘路径。
    let (_, json) = get_json(
        router,
        &api(&format!(
            "/rest/getCoverArt?id={}",
            artist_id_for("Disabled Artist")
        )),
    )
    .await;
    assert_eq!(json["subsonic-response"]["status"], "failed");
    assert_eq!(json["subsonic-response"]["error"]["code"], 70);

    // 更新数据库条目（updated_at 变化）后缓存键失效：重新读取磁盘。
    let mut album = library
        .get_item(zulu_id)
        .await
        .expect("item")
        .expect("album");
    album.title = "Zulu Album Renamed".to_owned();
    let mut draft = NewLibraryItem::new(
        root_id,
        LibraryItemType::MusicAlbum,
        &album.title,
        &album.path,
    );
    draft.artist = album.artist.clone();
    draft.album_artist = album.album_artist.clone();
    draft.genre = album.genre.clone();
    draft.year = album.year;
    let updated = library.upsert_item(&draft).await.expect("update album");
    assert!(updated.updated_at > album.updated_at);
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_bytes(response).await, new_cover_bytes);
}

#[tokio::test]
async fn artist_cover_art_falls_back_across_all_albums_of_that_artist() {
    let fixture = setup().await;
    let router = &fixture.router;
    let library = &fixture.state.library;
    let root_id = fixture.root_id;
    let root_path = PathBuf::from(&fixture.root_path);

    // 专辑 A 没有封面，专辑 B 有 cover.jpg；按排序 A 在 B 之前。
    let (_a_id, a_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "artist-x/a-album",
        "A Album",
        Some("Artist X"),
        Some("Artist X"),
        Some(2020),
        Some("Pop"),
    )
    .await;
    assert!(!a_dir.join("cover.jpg").exists());
    let (_b_id, b_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "artist-x/b-album",
        "B Album",
        Some("Artist X"),
        Some("Artist X"),
        Some(2021),
        Some("Pop"),
    )
    .await;
    let b_cover = vec![
        0xff_u8, 0xd8, 0xff, 0xe0, b'B', b' ', b'C', b'O', b'V', b'E', b'R',
    ];
    std::fs::write(b_dir.join("cover.jpg"), &b_cover).expect("write album B cover");

    let response = send(
        router,
        Method::GET,
        &api(&format!(
            "/rest/getCoverArt?id={}",
            artist_id_for("Artist X")
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "artist cover must fall back from album A to album B"
    );
    assert_eq!(body_bytes(response).await, b_cover);
}

#[tokio::test]
async fn cover_cache_revalidates_higher_priority_candidates_on_cache_hit() {
    let fixture = setup().await;
    let router = &fixture.router;
    let library = &fixture.state.library;
    let root_id = fixture.root_id;
    let root_path = PathBuf::from(&fixture.root_path);

    let (album_id, album_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "priority/poster",
        "Priority Album",
        Some("Priority Artist"),
        Some("Priority Artist"),
        Some(2022),
        Some("Pop"),
    )
    .await;
    let folder_cover = vec![
        0xff_u8, 0xd8, 0xff, 0xe0, b'F', b'O', b'L', b'D', b'E', b'R',
    ];
    std::fs::write(album_dir.join("cover.jpg"), &folder_cover).expect("write folder cover");
    // 数据库 poster_path 指向尚不存在的更高优先级 poster.jpg。
    let poster_path = album_dir.join("poster.jpg");
    let album = library
        .get_item(album_id)
        .await
        .expect("get album")
        .expect("album row");
    let mut draft = NewLibraryItem::new(
        root_id,
        LibraryItemType::MusicAlbum,
        &album.title,
        &album.path,
    );
    draft.album_artist = album.album_artist.clone();
    draft.artist = album.artist.clone();
    draft.genre = album.genre.clone();
    draft.year = album.year;
    draft.poster_path = Some(poster_path.to_string_lossy().into_owned());
    let album = library.upsert_item(&draft).await.expect("set poster_path");
    let album_id = album.id;

    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id=al-{album_id}")),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("etag")
        .to_owned();
    assert_eq!(body_bytes(response).await, folder_cover);

    // 不更新数据库 updated_at，只创建更高优先级 poster.jpg。
    let poster_cover = vec![
        0xff_u8, 0xd8, 0xff, 0xe0, b'P', b'O', b'S', b'T', b'E', b'R',
    ];
    std::fs::write(&poster_path, &poster_cover).expect("create poster");
    let hits_before = fixture.state.cover_cache.hits();
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id=al-{album_id}")),
        None,
        &[("if-none-match", etag.as_str())],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "new higher-priority poster must invalidate cached folder cover"
    );
    assert!(
        fixture.state.cover_cache.hits() > hits_before,
        "cache hit was attempted and revalidated"
    );
    let poster_etag = response
        .headers()
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .expect("poster etag")
        .to_owned();
    assert_ne!(poster_etag, etag);
    assert_eq!(body_bytes(response).await, poster_cover);

    // 内容改写但保持相同长度与 mtime：缓存复核只看 metadata，必须仍返回 304。
    // 若命中路径读取了完整图片（或重算 SHA-256），ETag 会变化并返回 200。
    let metadata = std::fs::metadata(&poster_path).expect("poster metadata");
    let original_modified = metadata.modified().expect("poster mtime");
    let mut same_stamp_bytes = poster_cover.clone();
    same_stamp_bytes[4] = b'X';
    std::fs::write(&poster_path, &same_stamp_bytes).expect("rewrite same length");
    std::fs::File::options()
        .write(true)
        .open(&poster_path)
        .expect("open poster")
        .set_modified(original_modified)
        .expect("restore mtime");
    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id=al-{album_id}")),
        None,
        &[("if-none-match", poster_etag.as_str())],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_MODIFIED,
        "unchanged metadata must return cached 304 without full-file read"
    );
}

#[tokio::test]
async fn unicode_search_genre_and_indexed_artist_id_use_rust_normalized_columns() {
    let fixture = setup().await;
    let router = &fixture.router;
    let library = &fixture.state.library;
    let root_id = fixture.root_id;
    let root_path = PathBuf::from(&fixture.root_path);

    // tab-only album_artist 必须回退到 artist = "Real"，并生成 ar-<sha16("Real")>。
    let (_album_id, album_dir) = seed_album(
        library,
        root_id,
        &root_path,
        "unicode/ete",
        "ÉTÉ",
        Some("\t"),
        Some("Real"),
        Some(2023),
        Some("  Électro  "),
    )
    .await;
    let cover = vec![0xFF_u8, 0xD8, 0xFF, 0xE0, b'U', b'N', b'I'];
    std::fs::write(album_dir.join("cover.jpg"), &cover).expect("write cover");
    seed_album(
        library,
        root_id,
        &root_path,
        "unicode/winter",
        "Winter",
        Some("Élise"),
        Some("Élise"),
        Some(2022),
        Some("Rock"),
    )
    .await;

    // Unicode 大小写折叠：ÉTÉ 可由 été 命中（SQLite LOWER 无法处理）。
    let (artists, albums, _songs) = search_names(router, "été").await;
    assert!(
        albums.iter().any(|name| name == "ÉTÉ"),
        "unicode album search: artists={artists:?} albums={albums:?}"
    );
    let (artists, _albums, _songs) = search_names(router, "élise").await;
    assert!(
        artists.iter().any(|name| name == "Élise"),
        "unicode artist search: {artists:?}"
    );

    // Unicode genre 过滤：trim + Unicode lowercase 的 genres_lower。
    assert_eq!(
        album_list_names(
            router,
            &format!("type=alphabeticalByName&genre={}", encode_query("électro"))
        )
        .await,
        ["ÉTÉ"]
    );
    assert_eq!(
        album_list_names(
            router,
            &format!("type=byGenre&genre={}", encode_query("électro"))
        )
        .await,
        ["ÉTÉ"]
    );

    let artist_id = artist_id_for("Real");
    let (_, json) = get_json(router, &api("/rest/getArtists")).await;
    let artists = json["subsonic-response"]["artists"]["index"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|index| index["artist"].as_array().cloned().unwrap_or_default())
        .collect::<Vec<_>>();
    let real = artists
        .iter()
        .find(|artist| artist["name"] == "Real")
        .expect("tab-only album_artist falls back to artist name");
    assert_eq!(real["id"], artist_id);

    let (_, json) = get_json(router, &api(&format!("/rest/getArtist?id={artist_id}"))).await;
    assert_eq!(json["subsonic-response"]["status"], "ok");
    let artist_albums = json["subsonic-response"]["artist"]["album"]
        .as_array()
        .expect("artist albums");
    assert_eq!(artist_albums.len(), 1);
    assert_eq!(artist_albums[0]["name"], "ÉTÉ");

    let response = send(
        router,
        Method::GET,
        &api(&format!("/rest/getCoverArt?id={artist_id}")),
        None,
        &[],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_bytes(response).await, cover);
}

#[tokio::test]
async fn subsonic_download_head_and_scrobble_lifecycle() {
    let fixture = setup_with_ttl(Duration::from_millis(400)).await;
    let tracker = fixture
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");

    // /rest/download 同样占上传带宽，注册播放会话。
    let download = send(
        &fixture.router,
        Method::GET,
        &api(&format!("/rest/download?id=tr-{}", fixture.track1_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(download.status(), StatusCode::OK);
    let _ = body_bytes(download).await;
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1, "download must register a session");
    assert!(snapshot[0].is_lan);
    tracker.clear();

    // HEAD /rest/stream 不注册播放会话。
    let head = send(
        &fixture.router,
        Method::HEAD,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[],
    )
    .await;
    assert_eq!(head.status(), StatusCode::OK);
    let _ = body_bytes(head).await;
    assert!(tracker.is_empty(), "HEAD stream must not register session");

    // submission=false 只续期已有会话，不创建新会话。
    let refresh_only = send(
        &fixture.router,
        Method::GET,
        &api(&format!(
            "/rest/scrobble?id=tr-{}&submission=false",
            fixture.track1_id
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(refresh_only.status(), StatusCode::OK);
    let _ = body_bytes(refresh_only).await;
    assert!(
        tracker.is_empty(),
        "submission=false must not create a playback session"
    );

    let unsatisfiable = send(
        &fixture.router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[("Range", "bytes=999999999-")],
    )
    .await;
    assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    let _ = body_bytes(unsatisfiable).await;
    assert!(
        tracker.is_empty(),
        "unsatisfiable range must not register a playback session"
    );

    // Range 播放流成功打开后才注册会话（127.0.0.1 → LAN）。
    let stream = send(
        &fixture.router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[("Range", "bytes=0-10")],
    )
    .await;
    assert_eq!(stream.status(), StatusCode::PARTIAL_CONTENT);
    let _ = body_bytes(stream).await;
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert!(snapshot[0].is_lan);

    assert!(
        snapshot[0].session_key.starts_with("subsonic:")
            && snapshot[0].session_key.contains(":127.0.0.1|"),
        "Subsonic key must be subsonic:<user>:<ip>|<c>, got {}",
        snapshot[0].session_key
    );

    // submission=false 续期：睡过原 TTL 的一半后续期，再睡过剩余一半；
    // 若不续期，会话会在第二次睡眠中过期。
    tokio::time::sleep(Duration::from_millis(250)).await;
    let renew = send(
        &fixture.router,
        Method::GET,
        &api(&format!(
            "/rest/scrobble?id=tr-{}&submission=false",
            fixture.track1_id
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(renew.status(), StatusCode::OK);
    let _ = body_bytes(renew).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        tracker.len(),
        1,
        "submission=false must renew the existing session past its TTL"
    );

    // 旧条目的 submission=true 到达时，正在播的会话仍然保留。
    let submitted = send(
        &fixture.router,
        Method::GET,
        &api(&format!(
            "/rest/scrobble?id=tr-{}&submission=true",
            fixture.track2_id
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(submitted.status(), StatusCode::OK);
    let _ = body_bytes(submitted).await;
    assert_eq!(
        tracker.len(),
        1,
        "submission=true must keep the active session"
    );
    assert_eq!(tracker.snapshot()[0].session_key, snapshot[0].session_key);
}

#[tokio::test]
async fn subsonic_long_stream_renews_past_short_ttl_and_waits_for_ttl_after_eof() {
    let fixture = setup_with_ttl(Duration::from_millis(240)).await;
    let tracker = fixture
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let long_path = PathBuf::from(&fixture.root_path)
        .join("Artist")
        .join("Album")
        .join("long.mp3");
    let payload = vec![0x5A_u8; 1024 * 1024];
    std::fs::write(&long_path, &payload).expect("long track writes");
    let mut draft = NewLibraryItem::new(
        fixture.root_id,
        LibraryItemType::Audio,
        "Long Track",
        long_path.to_string_lossy().into_owned(),
    );
    draft.parent_id = Some(fixture.album_id);
    draft.container = Some("mp3".to_owned());
    draft.file_size = Some(payload.len() as i64);
    draft.duration_ticks = Some(600 * 10_000_000);
    draft.media_streams = vec![MediaStream::new(0, MediaStreamType::Audio, "mp3")];
    let long = fixture
        .state
        .library
        .upsert_item(&draft)
        .await
        .expect("long item creates");

    let response = send(
        &fixture.router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", long.id)),
        None,
        &[],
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

#[tokio::test]
async fn subsonic_trusted_proxy_missing_or_invalid_xff_and_head_register_no_session() {
    let fixture = setup_with_ttl(Duration::from_secs(90)).await;
    let tracker = fixture
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let mut state = fixture.state.clone();
    state.trusted_proxies = TrustedProxies::parse("10.0.0.0/8").expect("trusted proxies");
    let router = build_subsonic_router(state);
    let peer = SocketAddr::from(([10, 0, 0, 5], 40_000));
    let stream_uri = api(&format!(
        "/rest/stream?id=tr-{}&c=TestClient",
        fixture.track1_id
    ));
    for bad_xff in [None, Some("bad-ip"), Some("10.0.0.9, bad"), Some("0.0.0.0")] {
        let response = send_with_peer(&router, Method::GET, &stream_uri, peer, bad_xff).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_bytes(response).await;
        assert!(
            tracker.is_empty(),
            "trusted proxy with missing/invalid XFF must not register session: {bad_xff:?}"
        );
    }
    let head = send_with_peer(
        &router,
        Method::HEAD,
        &stream_uri,
        peer,
        Some("203.0.113.10"),
    )
    .await;
    assert_eq!(head.status(), StatusCode::OK);
    let _ = body_bytes(head).await;
    assert!(
        tracker.is_empty(),
        "HEAD must not register a playback session"
    );

    let response = send_with_peer(
        &router,
        Method::GET,
        &stream_uri,
        peer,
        Some("203.0.113.10"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = body_bytes(response).await;
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        snapshot[0].client_ip,
        "203.0.113.10".parse::<std::net::IpAddr>().expect("ip")
    );
    assert!(!snapshot[0].is_lan);
    assert!(
        snapshot[0].session_key.starts_with("subsonic:")
            && snapshot[0]
                .session_key
                .ends_with(":203.0.113.10|TestClient"),
        "unexpected session key: {}",
        snapshot[0].session_key
    );
}

#[tokio::test]
async fn subsonic_submission_true_does_not_refresh_session() {
    let fixture = setup_with_ttl(Duration::from_millis(240)).await;
    let tracker = fixture
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");
    let stream = send(
        &fixture.router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[("Range", "bytes=0-10")],
    )
    .await;
    assert_eq!(stream.status(), StatusCode::PARTIAL_CONTENT);
    let _ = body_bytes(stream).await;
    assert_eq!(tracker.len(), 1);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let submitted = send(
        &fixture.router,
        Method::GET,
        &api(&format!(
            "/rest/scrobble?id=tr-{}&submission=true",
            fixture.track2_id
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(submitted.status(), StatusCode::OK);
    let _ = body_bytes(submitted).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        tracker.is_empty(),
        "submission=true must not refresh the active session"
    );
}

#[tokio::test]
async fn subsonic_scrobble_for_another_track_renews_session_without_overwriting_ip_or_bitrate() {
    let fixture = setup_with_ttl(Duration::from_millis(300)).await;
    let tracker = fixture
        .state
        .playback_sessions
        .clone()
        .expect("tracker configured");

    // track1（估算约 1 bps）以 127.0.0.1 建立 LAN 会话。
    let stream = send(
        &fixture.router,
        Method::GET,
        &api(&format!("/rest/stream?id=tr-{}", fixture.track1_id)),
        None,
        &[("Range", "bytes=0-10")],
    )
    .await;
    assert_eq!(stream.status(), StatusCode::PARTIAL_CONTENT);
    let _ = body_bytes(stream).await;
    let before = tracker.snapshot();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].bitrate_bps, Some(1));
    assert_eq!(
        before[0].client_ip,
        "127.0.0.1".parse::<std::net::IpAddr>().expect("ip")
    );
    assert!(before[0].is_lan);

    // 另一 track（track2，估算约 3 bps）的 submission=false 来自同一客户端：
    // 会话键匹配，只续期，不覆盖正在播放会话的码率/IP/LAN 分类。
    tokio::time::sleep(Duration::from_millis(120)).await;
    let renew = send(
        &fixture.router,
        Method::GET,
        &api(&format!(
            "/rest/scrobble?id=tr-{}&submission=false",
            fixture.track2_id
        )),
        None,
        &[],
    )
    .await;
    assert_eq!(renew.status(), StatusCode::OK);
    let _ = body_bytes(renew).await;
    let after = tracker.snapshot();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].bitrate_bps, before[0].bitrate_bps,
        "scrobble for another track must not overwrite the active session bitrate"
    );
    assert_eq!(
        after[0].client_ip, before[0].client_ip,
        "scrobble for another track must not overwrite the active session client IP"
    );
    assert_eq!(
        after[0].is_lan, before[0].is_lan,
        "scrobble for another track must not overwrite the active session LAN classification"
    );
    assert_eq!(
        after[0].session_key, before[0].session_key,
        "scrobble for another track must not replace the active session key"
    );

    // 原 TTL 已过：scrobble 必须已把会话续到新的 TTL 之后。
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(
        tracker.snapshot(),
        before,
        "scrobble for another track must renew the active session past its original TTL"
    );
}
