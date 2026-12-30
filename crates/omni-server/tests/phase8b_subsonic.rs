//! Phase 8B：内置 OpenSubsonic 服务器端到端集成测试。
//!
//! 覆盖隔离凭据生命周期、三种认证方式与 fail-closed 冲突拒绝、限流、JSON/XML 双格式
//! 与转义、`.view` 别名与 POST 表单、全部元数据端点、收藏跨用户隔离、scrobble、
//! 封面/流式 Range 206 与 symlink/根目录替换拒绝、信号量许可绑定响应体等。

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode, header};
use common::{
    Auth, HttpResponse, Session, TestApp, execute_router, protocol_request,
    synthetic_m4b_with_cover,
};
use md5::Md5;
use omni_storage::{LibraryItemType, LibraryRepo, NewLibraryItem, NewUser, hash_password};
use omni_subsonic::build_subsonic_router;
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

fn md5_hex(text: &str) -> String {
    use md5::Digest as _;
    let digest = Md5::digest(text.as_bytes());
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
    base: PathBuf,
    music_dir: PathBuf,
    music_root: i64,
    album_alpha: i64,
    album_embedded: i64,
    track_one: i64,
    track_two: i64,
    escape_track: i64,
    book_item: i64,
    alpha_dir: PathBuf,
    track_one_bytes: Vec<u8>,
    cover_bytes: Vec<u8>,
    embedded_cover_bytes: Vec<u8>,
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

async fn upsert(library: &LibraryRepo, draft: NewLibraryItem) -> i64 {
    library.upsert_item(&draft).await.expect("upsert item").id
}

async fn issue_credentials(app: &TestApp, session: &Session) -> (String, String) {
    let response = app
        .request(
            Method::POST,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "issue credentials failed: {}",
        response.text()
    );
    let body = response.json();
    (
        body["api_key"].as_str().expect("api_key").to_owned(),
        body["app_password"]
            .as_str()
            .expect("app_password")
            .to_owned(),
    )
}

async fn setup_fixture(label: &str) -> Fixture {
    let app = TestApp::new(label).await;
    let (session, _api_key) = app.bootstrap_admin(label).await;
    let base = std::fs::canonicalize(&app._dir.path).expect("canonical base");
    let music_dir = base.join("music");
    let alpha_dir = music_dir.join("alpha-album");
    let beta_dir = music_dir.join("beta-album");
    let embedded_dir = music_dir.join("embedded-album");
    let escape_dir = music_dir.join("escape-album");
    let disabled_dir = base.join("music-disabled");
    let disabled_album_dir = disabled_dir.join("hidden-album");
    let books_dir = base.join("audiobooks");
    for dir in [
        &alpha_dir,
        &beta_dir,
        &embedded_dir,
        &escape_dir,
        &disabled_album_dir,
        &books_dir,
    ] {
        std::fs::create_dir_all(dir).expect("create fixture dir");
    }

    let track_one_bytes = b"fLaC-ONE-BYTES-0123456789".to_vec();
    let track_two_bytes = b"fLaC-TWO-BYTES-abcdefghij".to_vec();
    let beta_bytes = b"ID3-BETA-MP3-BYTES-zyxwvu".to_vec();
    let cover_bytes = jpeg_bytes(b"ALPHA-COVER");
    let embedded_cover_bytes = jpeg_bytes(b"EMBEDDED-COVER");
    std::fs::write(alpha_dir.join("01-one.flac"), &track_one_bytes).expect("write track one");
    std::fs::write(alpha_dir.join("02-two.flac"), &track_two_bytes).expect("write track two");
    std::fs::write(alpha_dir.join("cover.jpg"), &cover_bytes).expect("write cover");
    std::fs::write(beta_dir.join("01-beta.mp3"), &beta_bytes).expect("write beta");
    std::fs::write(
        embedded_dir.join("track.m4b"),
        synthetic_m4b_with_cover(120, &[(0.0, "Intro")], &embedded_cover_bytes),
    )
    .expect("write embedded m4b");
    std::fs::write(escape_dir.join("track.mp3"), b"ESCAPE-MP3").expect("write escape");
    std::fs::write(disabled_album_dir.join("hidden.flac"), b"HIDDEN-FLAC").expect("write hidden");
    std::fs::write(books_dir.join("book.m4b"), b"BOOK-M4B").expect("write book");

    let music_root = create_root(&app, &session, "Music", "music", &music_dir, true).await;
    let disabled_root = create_root(
        &app,
        &session,
        "Disabled Music",
        "music",
        &disabled_dir,
        false,
    )
    .await;
    let books_root = create_root(&app, &session, "Books", "audiobooks", &books_dir, true).await;

    let library = app.state.library.clone();
    let alpha = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::MusicAlbum,
            "Alpha Album",
            alpha_dir.to_string_lossy(),
        );
        draft.sort_title = "alpha album".to_owned();
        draft.artist = Some("Alpha Artist".to_owned());
        draft.album_artist = Some("Alpha Artist".to_owned());
        draft.year = Some(2020);
        draft.genre = Some("Rock".to_owned());
        draft.etag = Some("alpha-etag".to_owned());
        draft
    })
    .await;
    let track_one = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::Audio,
            "Song One",
            alpha_dir.join("01-one.flac").to_string_lossy(),
        );
        draft.parent_id = Some(alpha);
        draft.sort_title = "song one".to_owned();
        draft.artist = Some("Alpha Artist".to_owned());
        draft.album_artist = Some("Alpha Artist".to_owned());
        draft.genre = Some("Rock".to_owned());
        draft.year = Some(2020);
        draft.container = Some("flac".to_owned());
        draft.file_size = Some(track_one_bytes.len() as i64);
        draft.duration_ticks = Some(180 * 10_000_000);
        draft.bitrate_kbps = Some(1000);
        draft.episode_number = Some(1);
        draft.etag = Some("one-etag".to_owned());
        draft
    })
    .await;
    let track_two = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::Audio,
            "Song Two",
            alpha_dir.join("02-two.flac").to_string_lossy(),
        );
        draft.parent_id = Some(alpha);
        draft.sort_title = "song two".to_owned();
        draft.artist = Some("Alpha Artist".to_owned());
        draft.album_artist = Some("Alpha Artist".to_owned());
        draft.genre = Some("Rock".to_owned());
        draft.year = Some(2020);
        draft.container = Some("flac".to_owned());
        draft.file_size = Some(track_two_bytes.len() as i64);
        draft.duration_ticks = Some(200 * 10_000_000);
        draft.bitrate_kbps = Some(900);
        draft.episode_number = Some(2);
        draft.etag = Some("two-etag".to_owned());
        draft
    })
    .await;

    let beta = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::MusicAlbum,
            "Beta Album",
            beta_dir.to_string_lossy(),
        );
        draft.sort_title = "beta album".to_owned();
        draft.artist = Some("Beta Artist".to_owned());
        draft.album_artist = Some("Beta Artist".to_owned());
        draft.year = Some(2021);
        draft.etag = Some("beta-etag".to_owned());
        draft
    })
    .await;
    let _track_beta = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::Audio,
            "Beta Song",
            beta_dir.join("01-beta.mp3").to_string_lossy(),
        );
        draft.parent_id = Some(beta);
        draft.artist = Some("Beta Artist".to_owned());
        draft.album_artist = Some("Beta Artist".to_owned());
        draft.container = Some("mp3".to_owned());
        draft.file_size = Some(beta_bytes.len() as i64);
        draft.duration_ticks = Some(120 * 10_000_000);
        draft.bitrate_kbps = Some(192);
        draft.episode_number = Some(1);
        draft.etag = Some("beta-track-etag".to_owned());
        draft
    })
    .await;

    let embedded = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::MusicAlbum,
            "Embedded Album",
            embedded_dir.to_string_lossy(),
        );
        draft.sort_title = "embedded album".to_owned();
        draft.artist = Some("Gamma Artist".to_owned());
        draft.album_artist = Some("Gamma Artist".to_owned());
        draft.year = Some(2019);
        draft.etag = Some("embedded-etag".to_owned());
        draft
    })
    .await;
    let _track_embedded = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::Audio,
            "Embedded Song",
            embedded_dir.join("track.m4b").to_string_lossy(),
        );
        draft.parent_id = Some(embedded);
        draft.artist = Some("Gamma Artist".to_owned());
        draft.album_artist = Some("Gamma Artist".to_owned());
        draft.container = Some("m4b".to_owned());
        draft.duration_ticks = Some(120 * 10_000_000);
        draft.episode_number = Some(1);
        draft.etag = Some("embedded-track-etag".to_owned());
        draft
    })
    .await;

    let escape_album = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::MusicAlbum,
            "Escape Album",
            escape_dir.to_string_lossy(),
        );
        draft.sort_title = "escape album".to_owned();
        draft.artist = Some("Echo Artist".to_owned());
        draft.album_artist = Some("Echo Artist".to_owned());
        draft.etag = Some("escape-etag".to_owned());
        draft
    })
    .await;
    let escape_track = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            music_root,
            LibraryItemType::Audio,
            "A <B> & \"C\" 'D'",
            escape_dir.join("track.mp3").to_string_lossy(),
        );
        draft.parent_id = Some(escape_album);
        draft.artist = Some("Echo Artist".to_owned());
        draft.album_artist = Some("Echo Artist".to_owned());
        draft.container = Some("mp3".to_owned());
        draft.duration_ticks = Some(30 * 10_000_000);
        draft.episode_number = Some(1);
        draft.etag = Some("escape-track-etag".to_owned());
        draft
    })
    .await;

    let hidden_album = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            disabled_root,
            LibraryItemType::MusicAlbum,
            "Hidden Album",
            disabled_album_dir.to_string_lossy(),
        );
        draft.artist = Some("Hidden Artist".to_owned());
        draft.album_artist = Some("Hidden Artist".to_owned());
        draft
    })
    .await;
    let _hidden_track = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            disabled_root,
            LibraryItemType::Audio,
            "Hidden Song",
            disabled_album_dir.join("hidden.flac").to_string_lossy(),
        );
        draft.parent_id = Some(hidden_album);
        draft.artist = Some("Hidden Artist".to_owned());
        draft.album_artist = Some("Hidden Artist".to_owned());
        draft.container = Some("flac".to_owned());
        draft
    })
    .await;

    let book_item = upsert(&library, {
        let mut draft = NewLibraryItem::new(
            books_root,
            LibraryItemType::Audiobook,
            "Audiobook Not Music",
            books_dir.join("book.m4b").to_string_lossy(),
        );
        draft.artist = Some("Book Author".to_owned());
        draft.container = Some("m4b".to_owned());
        draft
    })
    .await;

    Fixture {
        app,
        session,
        base,
        music_dir,
        music_root,
        album_alpha: alpha,
        album_embedded: embedded,
        track_one,
        track_two,
        escape_track,
        book_item,
        alpha_dir,
        track_one_bytes,
        cover_bytes,
        embedded_cover_bytes,
    }
}

fn json_envelope(response: &HttpResponse) -> Value {
    let body = response.json();
    body.get("subsonic-response")
        .cloned()
        .unwrap_or_else(|| panic!("missing subsonic-response: {body}"))
}

async fn subsonic(
    router: &Router,
    method: Method,
    path_and_query: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> HttpResponse {
    let request = protocol_request(method, path_and_query, headers, body);
    execute_router(router, request).await
}

async fn get_ok(router: &Router, query: &str) -> Value {
    let response = subsonic(
        router,
        Method::GET,
        &format!("/rest/{query}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "unexpected status for {query}: {}",
        response.text()
    );
    let envelope = json_envelope(&response);
    assert_eq!(
        envelope["status"], "ok",
        "expected ok for {query}: {envelope}"
    );
    envelope
}

#[tokio::test]
async fn credentials_lifecycle_rotates_and_never_leaks_secrets() {
    let fixture = setup_fixture("p8b-sub-cred").await;
    let app = &fixture.app;
    let session = &fixture.session;
    let user_id = session.user["id"].as_i64().expect("admin id");

    // 未认证不可访问。
    let unauth = app
        .request(
            Method::GET,
            "/api/v1/subsonic/credentials",
            Auth::None,
            None,
        )
        .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);

    let main_hash_before: String =
        sqlx::query_scalar("SELECT hashed_password FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_one(app.state.db.pool())
            .await
            .expect("main hash before");

    let initial = app
        .request(
            Method::GET,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(initial.status, StatusCode::OK);
    let initial = initial.json();
    assert_eq!(initial["configured"], false);
    assert!(initial["created_at"].is_null());
    assert!(initial["updated_at"].is_null());

    let created = app
        .request(
            Method::POST,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    assert_eq!(
        created
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let created_body = created.json();
    let api_key = created_body["api_key"]
        .as_str()
        .expect("api_key")
        .to_owned();
    let app_password = created_body["app_password"]
        .as_str()
        .expect("app_password")
        .to_owned();
    assert!(api_key.starts_with("opsub_"));
    assert!(api_key.len() > 20);
    assert_eq!(app_password.chars().count(), 24);
    assert_ne!(app_password, ADMIN_PASSWORD);

    // 数据库只保存 API Key 摘要与加密后的隔离密码。
    let (stored_hash, stored_enc): (String, String) = sqlx::query_as(
        "SELECT api_key_hash, app_password_enc FROM subsonic_credentials WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_one(app.state.db.pool())
    .await
    .expect("stored credential row");
    assert_eq!(stored_hash, sha256_hex(api_key.as_bytes()));
    assert!(!stored_hash.contains(&api_key));
    assert!(!stored_enc.contains(&app_password));
    assert!(!stored_enc.contains(ADMIN_PASSWORD));

    // 主登录密码哈希完全未被触碰。
    let main_hash_after: String =
        sqlx::query_scalar("SELECT hashed_password FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_one(app.state.db.pool())
            .await
            .expect("main hash after");
    assert_eq!(main_hash_before, main_hash_after);

    let listed = app
        .request(
            Method::GET,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(
        listed
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let listed_text = listed.text();
    assert!(!listed_text.contains(&api_key));
    assert!(!listed_text.contains(&app_password));
    let listed_json: Value = serde_json::from_str(&listed_text).expect("listed json");
    assert_eq!(listed_json["configured"], true);
    assert!(listed_json["created_at"].is_i64());
    assert!(listed_json["updated_at"].is_i64());

    // 新凭据立即可用。
    let router = omni_server::build_subsonic_app(&app.state);
    let envelope = get_ok(&router, &format!("ping?f=json&apiKey={api_key}")).await;
    assert_eq!(envelope["status"], "ok");

    // 轮换：旧 API Key 立即失效，新 Key 生效，created_at 保留。
    let rotated = app
        .request(
            Method::POST,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(rotated.status, StatusCode::OK);
    assert_eq!(
        rotated
            .headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let rotated_body = rotated.json();
    let new_key = rotated_body["api_key"]
        .as_str()
        .expect("new key")
        .to_owned();
    let new_app_password = rotated_body["app_password"]
        .as_str()
        .expect("new app password")
        .to_owned();
    assert_ne!(new_key, api_key);
    assert_ne!(new_app_password, app_password);
    assert_eq!(
        rotated_body["created_at"].as_i64(),
        created_body["created_at"].as_i64()
    );
    assert!(
        rotated_body["updated_at"].as_i64().expect("updated")
            > created_body["updated_at"]
                .as_i64()
                .expect("created updated")
    );

    let old_key_response = subsonic(
        &router,
        Method::GET,
        &format!("/rest/ping?f=json&apiKey={api_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&old_key_response)["error"]["code"], 40);
    let new_key_response = get_ok(&router, &format!("ping?f=json&apiKey={new_key}")).await;
    assert_eq!(new_key_response["status"], "ok");

    // DELETE 立即撤销全部隔离凭据，主登录密码仍可认证。
    let deleted = app
        .request(
            Method::DELETE,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let after_delete = app
        .request(
            Method::GET,
            "/api/v1/subsonic/credentials",
            Auth::Bearer(&session.access_token),
            None,
        )
        .await;
    assert_eq!(after_delete.json()["configured"], false);

    let revoked_key = subsonic(
        &router,
        Method::GET,
        &format!("/rest/ping?f=json&apiKey={new_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&revoked_key)["error"]["code"], 40);
    let revoked_app = subsonic(
        &router,
        Method::GET,
        &format!("/rest/ping?f=json&u=admin&p={new_app_password}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&revoked_app)["error"]["code"], 40);
    let main_still_works =
        get_ok(&router, &format!("ping?f=json&u=admin&p={ADMIN_PASSWORD}")).await;
    assert_eq!(main_still_works["status"], "ok");
}

#[tokio::test]
async fn auth_methods_fail_closed_and_login_throttle_locks() {
    let fixture = setup_fixture("p8b-sub-auth").await;
    let app = &fixture.app;
    let session = &fixture.session;
    let (api_key, app_password) = issue_credentials(app, session).await;
    let router = omni_server::build_subsonic_app(&app.state);

    // 现代 OpenSubsonic API Key。
    let ok = get_ok(&router, &format!("ping?f=json&apiKey={api_key}")).await;
    assert_eq!(ok["type"], "OmniPilot");
    assert_eq!(ok["version"], "1.16.1");
    assert_eq!(ok["openSubsonic"], true);

    // 标准 Subsonic：主登录密码明文与 enc:hex。
    assert_eq!(
        get_ok(&router, &format!("ping?f=json&u=admin&p={ADMIN_PASSWORD}")).await["status"],
        "ok"
    );
    let enc_hex = ADMIN_PASSWORD
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(
        get_ok(&router, &format!("ping?f=json&u=admin&p=enc:{enc_hex}")).await["status"],
        "ok"
    );

    // 标准 Subsonic：隔离 app 密码明文。
    assert_eq!(
        get_ok(&router, &format!("ping?f=json&u=admin&p={app_password}")).await["status"],
        "ok"
    );

    // 传统 MD5+salt：只匹配隔离 app 密码，绝不匹配主登录密码。
    let salt = "s4lt-123";
    let legacy_ok = get_ok(
        &router,
        &format!(
            "ping?f=json&u=admin&t={}&s={salt}",
            md5_hex(&format!("{app_password}{salt}"))
        ),
    )
    .await;
    assert_eq!(legacy_ok["status"], "ok");
    let legacy_main = subsonic(
        &router,
        Method::GET,
        &format!(
            "/rest/ping?f=json&u=admin&t={}&s={salt}",
            md5_hex(&format!("{ADMIN_PASSWORD}{salt}"))
        ),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(
        json_envelope(&legacy_main)["error"]["code"],
        40,
        "legacy MD5+salt must never accept the main login password"
    );

    // 冲突/不完整认证 fail-closed。
    for query in [
        format!("ping?f=json&apiKey={api_key}&u=admin&p={ADMIN_PASSWORD}"),
        format!("ping?f=json&u=admin&p={ADMIN_PASSWORD}&t=deadbeef&s=salt"),
        "ping?f=json&u=admin&t=deadbeef".to_owned(),
        "ping?f=json&u=admin&s=salt".to_owned(),
        "ping?f=json&u=admin".to_owned(),
        "ping?f=json".to_owned(),
        format!("ping?f=json&u=nobody&p={ADMIN_PASSWORD}"),
    ] {
        let response = subsonic(
            &router,
            Method::GET,
            &format!("/rest/{query}"),
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(
            json_envelope(&response)["error"]["code"],
            40,
            "query must be rejected fail-closed: {query}"
        );
    }

    // OTP 标记账号与停用账号不得经任何 Subsonic 认证方式绕过第二因素/停用状态。
    let otp_user = app
        .state
        .users
        .create(&NewUser {
            name: "otp-user".to_owned(),
            email: None,
            hashed_password: Some(hash_password(ADMIN_PASSWORD).expect("hash otp")),
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: true,
            otp_secret: None,
        })
        .await
        .expect("create otp user");
    let otp_api_key = "opsub_otp_user_key";
    app.state
        .subsonic_credentials
        .upsert(
            otp_user.id,
            &sha256_hex(otp_api_key.as_bytes()),
            "otp-app-password",
        )
        .await
        .expect("otp credentials");
    for query in [
        format!("ping?f=json&apiKey={otp_api_key}"),
        format!("ping?f=json&u=otp-user&p={ADMIN_PASSWORD}"),
        "ping?f=json&u=otp-user&p=otp-app-password".to_owned(),
        format!(
            "ping?f=json&u=otp-user&t={}&s=otp-salt",
            md5_hex("otp-app-passwordotp-salt")
        ),
    ] {
        let response = subsonic(
            &router,
            Method::GET,
            &format!("/rest/{query}"),
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(
            json_envelope(&response)["error"]["code"],
            40,
            "OTP account must be rejected for {query}"
        );
    }
    let disabled_user = app
        .state
        .users
        .create(&NewUser {
            name: "disabled-user".to_owned(),
            email: None,
            hashed_password: Some(hash_password(ADMIN_PASSWORD).expect("hash disabled")),
            is_active: false,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("create disabled user");
    app.state
        .subsonic_credentials
        .upsert(
            disabled_user.id,
            &sha256_hex(b"opsub_disabled_user_key"),
            "disabled-app-pass",
        )
        .await
        .expect("disabled credentials");
    let disabled_response = subsonic(
        &router,
        Method::GET,
        "/rest/ping?f=json&apiKey=opsub_disabled_user_key",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&disabled_response)["error"]["code"], 40);

    // 连续失败触发 LoginThrottle 锁定（RAII AttemptGuard 记录失败）：使用独立
    // 应用实例，避免此前 fail-closed 用例累计的失败次数干扰断言。
    let lock_fixture = setup_fixture("p8b-sub-auth-lock").await;
    let (lock_key, _) = issue_credentials(&lock_fixture.app, &lock_fixture.session).await;
    let lock_router = omni_server::build_subsonic_app(&lock_fixture.app.state);
    assert_eq!(
        get_ok(&lock_router, &format!("ping?f=json&apiKey={lock_key}")).await["status"],
        "ok"
    );
    for _ in 0..5 {
        let failed = subsonic(
            &lock_router,
            Method::GET,
            "/rest/ping?f=json&u=admin&p=wrong-password",
            &[],
            Vec::new(),
        )
        .await;
        if failed.status == StatusCode::OK {
            assert_eq!(json_envelope(&failed)["error"]["code"], 40);
        } else {
            assert_eq!(failed.status, StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let locked = subsonic(
        &lock_router,
        Method::GET,
        &format!("/rest/ping?f=json&u=admin&p={ADMIN_PASSWORD}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(locked.headers.get(header::RETRY_AFTER).is_some());
    assert_eq!(json_envelope(&locked)["error"]["code"], 0);
}

#[tokio::test]
async fn formats_xml_escaping_view_alias_post_and_jsonp_rejection() {
    let fixture = setup_fixture("p8b-sub-formats").await;
    let app = &fixture.app;
    let (api_key, _) = issue_credentials(app, &fixture.session).await;
    let router = omni_server::build_subsonic_app(&app.state);

    // JSON 输出。
    let json_response = subsonic(
        &router,
        Method::GET,
        &format!("/rest/ping?f=json&apiKey={api_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_response.status, StatusCode::OK);
    assert_eq!(
        json_response
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json; charset=utf-8")
    );
    let envelope = json_envelope(&json_response);
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["version"], "1.16.1");
    assert_eq!(envelope["type"], "OmniPilot");
    assert_eq!(envelope["openSubsonic"], true);
    assert!(envelope["serverVersion"].is_string());

    // f 缺省 → XML；.view 别名同样生效。
    let xml_response = subsonic(
        &router,
        Method::GET,
        &format!("/rest/ping.view?apiKey={api_key}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(xml_response.status, StatusCode::OK);
    assert_eq!(
        xml_response
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/xml; charset=utf-8")
    );
    let xml = xml_response.text();
    assert!(xml.contains("<subsonic-response"));
    assert!(xml.contains("status=\"ok\""));
    assert!(xml.contains("version=\"1.16.1\""));
    assert!(xml.contains("type=\"OmniPilot\""));
    assert!(xml.contains("openSubsonic=\"true\""));
    assert!(!xml.contains(&fixture.base.to_string_lossy().to_string()));

    // POST 表单 body 传参（.view 别名）。
    let post_form = subsonic(
        &router,
        Method::POST,
        "/rest/ping.view",
        &[("content-type", "application/x-www-form-urlencoded")],
        format!("f=json&apiKey={api_key}").into_bytes(),
    )
    .await;
    assert_eq!(post_form.status, StatusCode::OK);
    assert_eq!(json_envelope(&post_form)["status"], "ok");

    // GET query + POST body 混合传参。
    let mixed = subsonic(
        &router,
        Method::POST,
        &format!("/rest/ping?apiKey={api_key}"),
        &[("content-type", "application/x-www-form-urlencoded")],
        b"f=xml".to_vec(),
    )
    .await;
    assert_eq!(mixed.status, StatusCode::OK);
    assert!(mixed.text().contains("status=\"ok\""));

    // f=jsonp 被拒绝，绝不输出 JavaScript 或回显 callback。
    let jsonp = subsonic(
        &router,
        Method::GET,
        &format!("/rest/ping?f=jsonp&apiKey={api_key}&callback=alert(1)"),
        &[],
        Vec::new(),
    )
    .await;
    let content_type = jsonp
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(!content_type.contains("javascript"));
    let text = jsonp.text();
    assert!(!text.contains("alert(1)"));
    assert!(text.contains("failed"));
    assert!(
        text.contains(">10<") || text.contains("code=\"10\""),
        "jsonp rejection should use Subsonic error code 10: {text}"
    );

    // XML 转义：特殊字符标题不得注入标记。
    let xml_song = subsonic(
        &router,
        Method::GET,
        &format!(
            "/rest/getSong?apiKey={api_key}&id=tr-{}",
            fixture.escape_track
        ),
        &[],
        Vec::new(),
    )
    .await;
    let xml_song_text = xml_song.text();
    assert!(
        !xml_song_text.contains("A <B>"),
        "raw title must not break XML: {xml_song_text}"
    );
    assert!(xml_song_text.contains("A &lt;B&gt; &amp; &quot;C&quot; &apos;D&apos;"));
    let json_song = get_ok(
        &router,
        &format!(
            "getSong?f=json&apiKey={api_key}&id=tr-{}",
            fixture.escape_track
        ),
    )
    .await;
    assert_eq!(json_song["song"]["title"], "A <B> & \"C\" 'D'");
}

#[tokio::test]
async fn metadata_endpoints_listings_search_stars_and_scrobble() {
    let fixture = setup_fixture("p8b-sub-meta").await;
    let app = &fixture.app;
    let session = &fixture.session;
    let admin_id = session.user["id"].as_i64().expect("admin id");
    let (api_key, _) = issue_credentials(app, session).await;
    let router = omni_server::build_subsonic_app(&app.state);
    let auth = format!("f=json&apiKey={api_key}");

    // OpenSubsonic 扩展与许可证端点。
    let extensions = get_ok(&router, &format!("getOpenSubsonicExtensions?{auth}")).await;
    let extensions_list = extensions["openSubsonicExtensions"]
        .as_array()
        .expect("openSubsonicExtensions array");
    assert!(extensions_list.iter().any(|extension| {
        extension["name"] == "apiKeyAuthentication"
            && extension["versions"]
                .as_array()
                .is_some_and(|versions| versions.iter().any(|version| version == 1))
    }));
    let license = get_ok(&router, &format!("getLicense?{auth}")).await;
    assert_eq!(license["license"]["valid"], true);

    // getMusicFolders：只列出启用的 music 根目录，不含 disabled / audiobooks。
    let folders = get_ok(&router, &format!("getMusicFolders?{auth}")).await;
    let music_folders = folders["musicFolders"]["musicFolder"]
        .as_array()
        .expect("musicFolder array");
    assert_eq!(music_folders.len(), 1);
    assert_eq!(music_folders[0]["id"], fixture.music_root);
    assert_eq!(music_folders[0]["name"], "Music");
    let folders_text = serde_json::to_string(&folders).expect("serialize");
    assert!(!folders_text.contains("Hidden"));
    assert!(!folders_text.contains(&fixture.base.to_string_lossy().to_string()));

    // getArtists：按艺术家分组并索引。
    let artists = get_ok(&router, &format!("getArtists?{auth}")).await;
    let indices = artists["artists"]["index"].as_array().expect("index array");
    assert!(indices.iter().any(|index| index["name"] == "A"));
    let alpha_artist = indices
        .iter()
        .flat_map(|index| index["artist"].as_array().cloned().unwrap_or_default())
        .find(|artist| artist["name"] == "Alpha Artist")
        .expect("Alpha Artist listed");
    let alpha_artist_id = alpha_artist["id"].as_str().expect("artist id").to_owned();
    assert!(alpha_artist_id.starts_with("ar-"));
    assert_eq!(alpha_artist["albumCount"], 1);

    // getArtist：解析合成 ID 并返回专辑。
    let artist = get_ok(&router, &format!("getArtist?{auth}&id={alpha_artist_id}")).await;
    assert_eq!(artist["artist"]["name"], "Alpha Artist");
    let artist_albums = artist["artist"]["album"].as_array().expect("album array");
    assert_eq!(artist_albums.len(), 1);
    assert_eq!(artist_albums[0]["name"], "Alpha Album");

    // getAlbum：有序曲目与完整元数据，path 为相对路径。
    let album = get_ok(
        &router,
        &format!("getAlbum?{auth}&id=al-{}", fixture.album_alpha),
    )
    .await;
    assert_eq!(album["album"]["name"], "Alpha Album");
    assert_eq!(album["album"]["artist"], "Alpha Artist");
    assert_eq!(album["album"]["songCount"], 2);
    assert_eq!(album["album"]["duration"], 380);
    let songs = album["album"]["song"].as_array().expect("song array");
    assert_eq!(songs.len(), 2);
    assert_eq!(songs[0]["title"], "Song One");
    assert_eq!(songs[1]["title"], "Song Two");
    assert_eq!(songs[0]["id"], format!("tr-{}", fixture.track_one));
    assert_eq!(songs[0]["suffix"], "flac");
    assert_eq!(songs[0]["duration"], 180);
    assert_eq!(songs[0]["bitRate"], 1000);
    assert_eq!(songs[0]["contentType"], "audio/flac");
    assert_eq!(songs[0]["path"], "alpha-album/01-one.flac");
    assert!(!songs[0]["path"].as_str().unwrap_or("").starts_with('/'));
    assert!(
        !serde_json::to_string(&album)
            .expect("serialize")
            .contains(&fixture.base.to_string_lossy().to_string())
    );

    // getSong：单曲元数据；非法/跨类型 ID → 错误码 70。
    let song = get_ok(
        &router,
        &format!("getSong?{auth}&id=tr-{}", fixture.track_two),
    )
    .await;
    assert_eq!(song["song"]["title"], "Song Two");
    assert_eq!(song["song"]["album"], "Alpha Album");
    assert_eq!(song["song"]["track"], 2);
    let missing = subsonic(
        &router,
        Method::GET,
        &format!("/rest/getSong?{auth}&id=tr-999999"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&missing)["error"]["code"], 70);
    let wrong_type = subsonic(
        &router,
        Method::GET,
        &format!("/rest/getSong?{auth}&id=al-{}", fixture.album_alpha),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&wrong_type)["error"]["code"], 70);
    let audiobook = subsonic(
        &router,
        Method::GET,
        &format!("/rest/getSong?{auth}&id=tr-{}", fixture.book_item),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&audiobook)["error"]["code"], 70);

    // getAlbumList2：各类型排序、分页与上限。
    let newest = get_ok(&router, &format!("getAlbumList2?{auth}&type=newest&size=2")).await;
    assert_eq!(
        newest["albumList2"]["album"]
            .as_array()
            .expect("albums")
            .len(),
        2
    );
    let alpha_byname = get_ok(
        &router,
        &format!("getAlbumList2?{auth}&type=alphabeticalByName&size=10"),
    )
    .await;
    let names: Vec<&str> = alpha_byname["albumList2"]["album"]
        .as_array()
        .expect("albums")
        .iter()
        .filter_map(|album| album["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "Alpha Album",
            "Beta Album",
            "Embedded Album",
            "Escape Album"
        ]
    );
    let by_artist = get_ok(
        &router,
        &format!("getAlbumList2?{auth}&type=alphabeticalByArtist&size=10"),
    )
    .await;
    let artist_names: Vec<&str> = by_artist["albumList2"]["album"]
        .as_array()
        .expect("albums")
        .iter()
        .filter_map(|album| album["artist"].as_str())
        .collect();
    assert_eq!(
        artist_names,
        vec!["Alpha Artist", "Beta Artist", "Echo Artist", "Gamma Artist"]
    );
    let offset = get_ok(
        &router,
        &format!("getAlbumList2?{auth}&type=alphabeticalByName&size=2&offset=2"),
    )
    .await;
    let offset_names: Vec<&str> = offset["albumList2"]["album"]
        .as_array()
        .expect("albums")
        .iter()
        .filter_map(|album| album["name"].as_str())
        .collect();
    assert_eq!(offset_names, vec!["Embedded Album", "Escape Album"]);
    let random = get_ok(
        &router,
        &format!("getAlbumList2?{auth}&type=random&size=500"),
    )
    .await;
    assert_eq!(
        random["albumList2"]["album"]
            .as_array()
            .expect("albums")
            .len(),
        4
    );

    // search3：大小写不敏感匹配与缺失参数拒绝。
    let search = get_ok(&router, &format!("search3?{auth}&query=alpha")).await;
    let found_albums = search["searchResult3"]["album"].as_array().expect("albums");
    assert!(
        found_albums
            .iter()
            .any(|album| album["name"] == "Alpha Album")
    );
    let found_artists = search["searchResult3"]["artist"]
        .as_array()
        .expect("artists");
    assert!(
        found_artists
            .iter()
            .any(|artist| artist["name"] == "Alpha Artist")
    );
    let found_songs = search["searchResult3"]["song"].as_array().expect("songs");
    assert!(found_songs.iter().any(|song| song["title"] == "Song One"));
    let search_beta = get_ok(&router, &format!("search3?{auth}&query=Beta")).await;
    assert!(
        search_beta["searchResult3"]["song"]
            .as_array()
            .expect("songs")
            .iter()
            .any(|song| song["title"] == "Beta Song")
    );
    let missing_query = subsonic(
        &router,
        Method::GET,
        &format!("/rest/search3?{auth}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&missing_query)["error"]["code"], 10);

    // star / getStarred2 / getAlbumList2 type=starred，跨用户隔离。
    let star = get_ok(&router, &format!("star?{auth}&id=tr-{}", fixture.track_one)).await;
    assert_eq!(star["status"], "ok");
    let starred = get_ok(&router, &format!("getStarred2?{auth}")).await;
    let starred_songs = starred["starred2"]["song"]
        .as_array()
        .expect("starred songs");
    assert_eq!(starred_songs.len(), 1);
    assert_eq!(starred_songs[0]["id"], format!("tr-{}", fixture.track_one));
    let starred_albums = get_ok(&router, &format!("getAlbumList2?{auth}&type=starred")).await;
    let starred_album_ids: Vec<&str> = starred_albums["albumList2"]["album"]
        .as_array()
        .expect("albums")
        .iter()
        .filter_map(|album| album["id"].as_str())
        .collect();
    assert_eq!(
        starred_album_ids,
        vec![format!("al-{}", fixture.album_alpha).as_str()]
    );

    // 第二用户：独立凭据与独立收藏，互不可见。
    let bob = app
        .state
        .users
        .create(&NewUser {
            name: "bob-subsonic".to_owned(),
            email: None,
            hashed_password: Some(hash_password(BOB_PASSWORD).expect("hash bob")),
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("create bob");
    let bob_session = app.login("bob-subsonic", BOB_PASSWORD).await;
    let (bob_key, _) = issue_credentials(app, &bob_session).await;
    let bob_auth = format!("f=json&apiKey={bob_key}");
    let bob_starred = get_ok(&router, &format!("getStarred2?{bob_auth}")).await;
    assert!(
        bob_starred["starred2"]["song"]
            .as_array()
            .expect("bob starred")
            .is_empty(),
        "bob must not see admin's stars"
    );
    let _ = get_ok(
        &router,
        &format!("star?{bob_auth}&id=tr-{}", fixture.track_two),
    )
    .await;
    let admin_starred_after = get_ok(&router, &format!("getStarred2?{auth}")).await;
    let admin_ids: Vec<&str> = admin_starred_after["starred2"]["song"]
        .as_array()
        .expect("admin starred")
        .iter()
        .filter_map(|song| song["id"].as_str())
        .collect();
    assert_eq!(
        admin_ids,
        vec![format!("tr-{}", fixture.track_one).as_str()]
    );
    let bob_starred_after = get_ok(&router, &format!("getStarred2?{bob_auth}")).await;
    let bob_ids: Vec<&str> = bob_starred_after["starred2"]["song"]
        .as_array()
        .expect("bob starred")
        .iter()
        .filter_map(|song| song["id"].as_str())
        .collect();
    assert_eq!(bob_ids, vec![format!("tr-{}", fixture.track_two).as_str()]);

    let _ = get_ok(
        &router,
        &format!("unstar?{auth}&id=tr-{}", fixture.track_one),
    )
    .await;
    let unstarred = get_ok(&router, &format!("getStarred2?{auth}")).await;
    assert!(
        unstarred["starred2"]["song"]
            .as_array()
            .expect("starred")
            .is_empty()
    );

    // scrobble 更新用户播放状态，recent 专辑列表随之变化。
    let _ = get_ok(
        &router,
        &format!(
            "scrobble?{auth}&id=tr-{}&submission=true",
            fixture.track_two
        ),
    )
    .await;
    let state = app
        .state
        .play_states
        .get(admin_id, fixture.track_two)
        .await
        .expect("play state")
        .expect("played");
    assert!(state.played);
    assert!(state.play_count >= 1);
    assert!(state.last_played_at.is_some());
    let recent = get_ok(&router, &format!("getAlbumList2?{auth}&type=recent&size=5")).await;
    let recent_names: Vec<&str> = recent["albumList2"]["album"]
        .as_array()
        .expect("recent albums")
        .iter()
        .filter_map(|album| album["name"].as_str())
        .collect();
    assert_eq!(recent_names.first().copied(), Some("Alpha Album"));

    // 第二用户不能看到 admin 的播放状态派生结果。
    let bob_recent = get_ok(
        &router,
        &format!("getAlbumList2?{bob_auth}&type=recent&size=5"),
    )
    .await;
    assert!(
        bob_recent["albumList2"]["album"]
            .as_array()
            .expect("bob recent")
            .is_empty(),
        "bob recent must be empty (no personal play history) and never inherit admin's"
    );
    let _ = bob;
}

#[tokio::test]
async fn cover_and_stream_reject_symlinks_and_hold_semaphore_permits() {
    let fixture = setup_fixture("p8b-sub-media").await;
    let app = &fixture.app;
    let (api_key, _) = issue_credentials(app, &fixture.session).await;
    let router = omni_server::build_subsonic_app(&app.state);
    let auth = format!("f=json&apiKey={api_key}");

    // 文件夹封面（cover.jpg）+ ETag 304 + Cache-Control。
    let cover = subsonic(
        &router,
        Method::GET,
        &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_alpha),
        &[],
        Vec::new(),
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
    assert_eq!(cover.bytes, fixture.cover_bytes);
    let not_modified = subsonic(
        &router,
        Method::GET,
        &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_alpha),
        &[("if-none-match", etag.as_str())],
        Vec::new(),
    )
    .await;
    assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);
    assert!(not_modified.bytes.is_empty());

    // 嵌入封面（M4B covr）。
    let embedded = subsonic(
        &router,
        Method::GET,
        &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_embedded),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(embedded.status, StatusCode::OK, "{}", embedded.text());
    assert_eq!(embedded.bytes, fixture.embedded_cover_bytes);

    // stream Range 206，忽略转码参数；download 附件头。
    let stream = subsonic(
        &router,
        Method::GET,
        &format!(
            "/rest/stream?{auth}&id=tr-{}&format=mp3&maxBitRate=64",
            fixture.track_one
        ),
        &[("range", "bytes=0-3")],
        Vec::new(),
    )
    .await;
    assert_eq!(stream.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&stream.bytes, &fixture.track_one_bytes[..4]);
    assert_eq!(
        stream
            .headers
            .get(header::ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        stream
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("audio/flac")
    );
    assert_eq!(
        stream
            .headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok()),
        Some(format!("bytes 0-3/{}", fixture.track_one_bytes.len()).as_str())
    );
    let full = subsonic(
        &router,
        Method::GET,
        &format!("/rest/stream?{auth}&id=tr-{}", fixture.track_one),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.bytes, fixture.track_one_bytes);

    let download = subsonic(
        &router,
        Method::GET,
        &format!("/rest/download?{auth}&id=tr-{}", fixture.track_one),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(download.status, StatusCode::OK);
    assert_eq!(download.bytes, fixture.track_one_bytes);
    let disposition = download
        .headers
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .expect("content disposition");
    assert!(disposition.starts_with("attachment"));
    assert!(disposition.contains("01-one.flac"));
    assert!(!disposition.contains(&fixture.base.to_string_lossy().to_string()));

    // 有声书曲目不允许经 Subsonic stream 暴露。
    let audiobook_stream = subsonic(
        &router,
        Method::GET,
        &format!("/rest/stream?{auth}&id=tr-{}", fixture.book_item),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(json_envelope(&audiobook_stream)["error"]["code"], 70);

    // 信号量许可绑定响应体：file_read_semaphore(1) 持有期间第二次封面请求 429。
    let limited_state = omni_server::build_subsonic_state(&app.state)
        .with_file_read_semaphore(Arc::new(Semaphore::new(1)));
    let limited_router = build_subsonic_router(limited_state);
    let first_request = protocol_request(
        Method::GET,
        &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_alpha),
        &[],
        Vec::new(),
    );
    let first = limited_router
        .clone()
        .oneshot(first_request)
        .await
        .expect("first cover response");
    assert_eq!(first.status(), StatusCode::OK);
    let second = subsonic(
        &limited_router,
        Method::GET,
        &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_alpha),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(
        second.status,
        StatusCode::TOO_MANY_REQUESTS,
        "cover permit must be held until the response body is dropped"
    );
    drop(first);
    let third = subsonic(
        &limited_router,
        Method::GET,
        &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_alpha),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(third.status, StatusCode::OK);

    // 信号量许可绑定响应体：stream_semaphore(1)。
    let limited_stream_state = omni_server::build_subsonic_state(&app.state)
        .with_stream_semaphore(Arc::new(Semaphore::new(1)));
    let limited_stream_router = build_subsonic_router(limited_stream_state);
    let first_stream_request = protocol_request(
        Method::GET,
        &format!("/rest/stream?{auth}&id=tr-{}", fixture.track_one),
        &[],
        Vec::new(),
    );
    let first_stream = limited_stream_router
        .clone()
        .oneshot(first_stream_request)
        .await
        .expect("first stream response");
    assert_eq!(first_stream.status(), StatusCode::OK);
    let second_stream = subsonic(
        &limited_stream_router,
        Method::GET,
        &format!("/rest/stream?{auth}&id=tr-{}", fixture.track_one),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(
        second_stream.status,
        StatusCode::TOO_MANY_REQUESTS,
        "stream permit must be held until the response body is dropped"
    );
    drop(first_stream);
    let third_stream = subsonic(
        &limited_stream_router,
        Method::GET,
        &format!("/rest/stream?{auth}&id=tr-{}", fixture.track_one),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(third_stream.status, StatusCode::OK);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // 用指向根目录外敏感文件的 symlink 替换已索引音频文件：流式读取必须拒绝。
        let outside = fixture.base.join("outside-secret.bin");
        std::fs::write(&outside, b"TOP-SECRET-OUTSIDE-CONTENT").expect("write outside");
        let indexed = fixture.alpha_dir.join("01-one.flac");
        std::fs::remove_file(&indexed).expect("remove real track");
        symlink(&outside, &indexed).expect("symlink track");
        let symlinked = subsonic(
            &router,
            Method::GET,
            &format!("/rest/stream?{auth}&id=tr-{}", fixture.track_one),
            &[],
            Vec::new(),
        )
        .await;
        let symlinked_envelope = json_envelope(&symlinked);
        assert_eq!(symlinked_envelope["status"], "failed");
        assert!(symlinked_envelope["error"]["code"].is_i64());
        assert!(!symlinked.text().contains("TOP-SECRET-OUTSIDE-CONTENT"));
        std::fs::remove_file(&indexed).expect("remove symlink");
        std::fs::write(&indexed, &fixture.track_one_bytes).expect("restore track");

        // 封面文件被替换为 symlink：封面读取必须拒绝，不得泄露外部文件。
        let cover_path = fixture.alpha_dir.join("cover.jpg");
        std::fs::remove_file(&cover_path).expect("remove cover");
        symlink(&outside, &cover_path).expect("symlink cover");
        let symlinked_cover = subsonic(
            &router,
            Method::GET,
            &format!("/rest/getCoverArt?{auth}&id=al-{}", fixture.album_alpha),
            &[],
            Vec::new(),
        )
        .await;
        let symlinked_cover_envelope = json_envelope(&symlinked_cover);
        assert_eq!(symlinked_cover_envelope["status"], "failed");
        assert!(symlinked_cover_envelope["error"]["code"].is_i64());
        assert!(
            !symlinked_cover
                .text()
                .contains("TOP-SECRET-OUTSIDE-CONTENT")
        );
        std::fs::remove_file(&cover_path).expect("remove cover symlink");
        std::fs::write(&cover_path, &fixture.cover_bytes).expect("restore cover");

        // 根目录整体被替换为 symlink（指向含同名相对布局的外部目录）：必须拒绝。
        let real_root = fixture.base.join("music-real");
        std::fs::rename(&fixture.music_dir, &real_root).expect("rename real root");
        let outside_root = fixture.base.join("outside-root");
        std::fs::create_dir_all(outside_root.join("alpha-album")).expect("outside album dir");
        std::fs::write(
            outside_root.join("alpha-album").join("01-one.flac"),
            b"ROOT-SWAP-SECRET",
        )
        .expect("write outside track");
        symlink(&outside_root, &fixture.music_dir).expect("root symlink swap");
        let swapped = subsonic(
            &router,
            Method::GET,
            &format!("/rest/stream?{auth}&id=tr-{}", fixture.track_one),
            &[],
            Vec::new(),
        )
        .await;
        let swapped_envelope = json_envelope(&swapped);
        assert_eq!(swapped_envelope["status"], "failed");
        assert!(swapped_envelope["error"]["code"].is_i64());
        assert!(!swapped.text().contains("ROOT-SWAP-SECRET"));
        std::fs::remove_file(&fixture.music_dir).expect("remove root symlink");
        std::fs::rename(&real_root, &fixture.music_dir).expect("restore real root");
    }
}
