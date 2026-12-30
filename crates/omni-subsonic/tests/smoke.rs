//! 端到端冒烟测试：真实 SQLite + 真实文件 + 真实路由，覆盖主要协议路径。
//!
//! 与宿主集成测试互补：这里只使用公开 API 与本 crate 的依赖，不修改其它 crate。

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Response, StatusCode};
use md5::{Digest, Md5};
use omni_emby::{EmbyAuth, EmbyError, LoginThrottle};
use omni_storage::{
    CredentialVault, Database, LibraryItemType, LibraryRepo, LibraryRootKind, NewLibraryItem,
    NewLibraryRoot, NewUser, PlayStateRepo, SubsonicCredentialRepo, SubsonicStarRepo, UserRepo,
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
    .with_server_version(SERVER_VERSION);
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
