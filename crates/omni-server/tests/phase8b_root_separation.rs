//! Phase 8B：Emby 与 Audiobookshelf 根目录隔离（M7）端到端集成测试。
//!
//! 同一 `audiobooks` 根目录与同一本有声书必须只出现在 Audiobookshelf 协议面：
//! Emby 的 Views / Items / Latest / Resume / Counts 均不得暴露它，播放、直连流、
//! 字幕、封面、进度上报与已播放状态对 `Audiobook` 条目及其 `Audio` 子条目一律 404；
//! 同时 Movies / Music 根目录在 Emby 侧保持原样可见。

mod common;

use std::path::Path;
use std::sync::OnceLock;

use axum::Router;
use axum::http::{Method, StatusCode};
use common::{HttpResponse, TestApp, execute_router, protocol_request, synthetic_m4b};
use omni_server::{build_abs_app, build_emby_app};
use omni_storage::{
    LibraryItemFilter, LibraryItemType, LibraryRoot, LibraryRootKind, MediaStream, MediaStreamType,
    NewLibraryItem, NewLibraryRoot,
};
use serde_json::{Value, json};

const ADMIN_PASSWORD: &str = "AdminPass123!";

fn jpeg_bytes(label: &[u8]) -> Vec<u8> {
    let mut bytes = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01,
    ];
    bytes.extend_from_slice(label);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

/// 扫描互斥锁：直接调用 scanner 时同进程并行测试的自增 root_id 可能相同，必须串行化。
fn scan_lock() -> &'static tokio::sync::Mutex<()> {
    static SCAN_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    SCAN_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct Fixture {
    app: TestApp,
    admin_id: i64,
    books_root: LibraryRoot,
    movies_root: LibraryRoot,
    music_root: LibraryRoot,
    movie_id: i64,
    album_id: i64,
    music_audio_id: i64,
    solo_id: i64,
    saga_id: i64,
    child_ids: Vec<i64>,
    subtitle_book_id: i64,
}

async fn create_root(
    library: &omni_storage::LibraryRepo,
    name: &str,
    kind: LibraryRootKind,
    path: &Path,
) -> LibraryRoot {
    library
        .create_root(&NewLibraryRoot {
            name: name.to_owned(),
            kind,
            path: path.to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("create library root")
}

async fn setup_fixture(label: &str) -> Fixture {
    let app = TestApp::new(label).await;
    let (session, _api_key) = app.bootstrap_admin(label).await;
    let admin_id = session.user["id"].as_i64().expect("admin id");
    let base = std::fs::canonicalize(&app._dir.path).expect("canonical base");
    let books_dir = base.join("books");
    let author_dir = books_dir.join("Author");
    let saga_dir = books_dir.join("Saga");
    let subtitled_dir = books_dir.join("Subtitled");
    let movies_dir = base.join("movies");
    for dir in [&author_dir, &saga_dir, &subtitled_dir, &movies_dir] {
        std::fs::create_dir_all(dir).expect("create fixture dir");
    }

    // 单文件 Audiobook（带本地封面）与多文件文件夹 Audiobook（3 个 Audio 子条目）。
    let cover = jpeg_bytes(b"PHASE8B-ROOT-SEPARATION-COVER");
    std::fs::write(
        author_dir.join("Book.m4b"),
        synthetic_m4b(600, &[(0.0, "Chapter One"), (300.0, "Chapter Two")]),
    )
    .expect("write solo book");
    std::fs::write(author_dir.join("cover.jpg"), &cover).expect("write solo cover");
    std::fs::write(
        saga_dir.join("01.m4b"),
        synthetic_m4b(100, &[(0.0, "Part A")]),
    )
    .expect("write track 1");
    std::fs::write(saga_dir.join("02.m4b"), synthetic_m4b(120, &[])).expect("write track 2");
    std::fs::write(saga_dir.join("03.m4b"), synthetic_m4b(80, &[])).expect("write track 3");
    std::fs::write(saga_dir.join("cover.jpg"), &cover).expect("write saga cover");

    let library = app.state.library.clone();
    let books_root = create_root(
        &library,
        "Audiobooks",
        LibraryRootKind::Audiobooks,
        &books_dir,
    )
    .await;
    let movies_root = create_root(&library, "Movies", LibraryRootKind::Movies, &movies_dir).await;
    let music_root = create_root(
        &library,
        "Music",
        LibraryRootKind::Music,
        &base.join("music"),
    )
    .await;

    // Emby 侧的正向对照：Movies / Music 根目录（含 MusicAlbum 与 Audio）必须保持可见。
    let movie = library
        .upsert_item(&NewLibraryItem::new(
            movies_root.id,
            LibraryItemType::Movie,
            "Visible Movie",
            movies_dir.join("Visible Movie.mkv").to_string_lossy(),
        ))
        .await
        .expect("upsert movie");
    let album = library
        .upsert_item(&NewLibraryItem::new(
            music_root.id,
            LibraryItemType::MusicAlbum,
            "Visible Album",
            base.join("music").join("Visible Album").to_string_lossy(),
        ))
        .await
        .expect("upsert music album");
    let mut music_audio_draft = NewLibraryItem::new(
        music_root.id,
        LibraryItemType::Audio,
        "Visible Track",
        base.join("music")
            .join("Visible Track.wav")
            .to_string_lossy(),
    );
    music_audio_draft.parent_id = Some(album.id);
    let music_audio = library
        .upsert_item(&music_audio_draft)
        .await
        .expect("upsert music audio");

    // 扫描期间持有进程级互斥锁，避免并行测试的 root_id 碰撞触发 ScanInProgress。
    let _guard = scan_lock().lock().await;
    let stats = omni_emby::scan_library_root(&library, &books_root)
        .await
        .expect("scan audiobooks root");
    assert_eq!(stats.errors, 0, "scan errors: {stats:?}");
    assert_eq!(stats.files_seen, 4, "scan files: {stats:?}");
    assert_eq!(stats.items_added, 5, "scan items: {stats:?}");

    let audiobooks = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![books_root.id]),
            item_types: vec![LibraryItemType::Audiobook],
            ..LibraryItemFilter::default()
        })
        .await
        .expect("list audiobooks");
    assert_eq!(audiobooks.len(), 2, "scanned audiobooks: {audiobooks:?}");
    let solo = audiobooks
        .iter()
        .find(|item| item.title == "Book")
        .unwrap_or_else(|| panic!("solo book missing: {audiobooks:?}"));
    let saga = audiobooks
        .iter()
        .find(|item| item.title == "Saga")
        .unwrap_or_else(|| panic!("saga book missing: {audiobooks:?}"));
    assert_eq!(solo.item_type, LibraryItemType::Audiobook);
    assert_eq!(saga.item_type, LibraryItemType::Audiobook);
    assert!(
        solo.poster_path.is_some(),
        "fixture must give the audiobook a local poster so the Emby image 404 is meaningful"
    );

    let children = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![books_root.id]),
            parent_id: Some(saga.id),
            item_types: vec![LibraryItemType::Audio],
            ..LibraryItemFilter::default()
        })
        .await
        .expect("list saga children");
    assert_eq!(children.len(), 3, "saga children: {children:?}");
    let child_ids: Vec<i64> = children.iter().map(|child| child.id).collect();

    // 带外挂字幕流的 Audiobook 条目（存储直写）：用于验证 Emby 字幕端点同样 404。
    let subtitle_path = subtitled_dir.join("Book.srt");
    std::fs::write(
        &subtitle_path,
        "1\n00:00:00,000 --> 00:00:01,000\nphase8b root separation\n",
    )
    .expect("write external subtitle");
    let mut subtitle_stream = MediaStream::new(0, MediaStreamType::Subtitle, "srt");
    subtitle_stream.is_external = true;
    subtitle_stream.subtitle_format = Some("srt".to_owned());
    subtitle_stream.external_path = Some(subtitle_path.to_string_lossy().into_owned());
    let mut subtitle_draft = NewLibraryItem::new(
        books_root.id,
        LibraryItemType::Audiobook,
        "Subtitled Book",
        subtitled_dir.join("Book.m4b").to_string_lossy(),
    );
    subtitle_draft.media_streams = vec![subtitle_stream];
    let subtitle_book = library
        .upsert_item(&subtitle_draft)
        .await
        .expect("upsert subtitled audiobook");

    Fixture {
        app,
        admin_id,
        books_root,
        movies_root,
        music_root,
        movie_id: movie.id,
        album_id: album.id,
        music_audio_id: music_audio.id,
        solo_id: solo.id,
        saga_id: saga.id,
        child_ids,
        subtitle_book_id: subtitle_book.id,
    }
}

async fn send_emby(
    router: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> HttpResponse {
    let mut headers: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    if let Some(token) = token {
        headers.push(("x-emby-token", token));
    }
    let bytes = body
        .map(|value| serde_json::to_vec(value).expect("body serializes"))
        .unwrap_or_default();
    execute_router(router, protocol_request(method, path, &headers, bytes)).await
}

async fn send_abs(
    router: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> HttpResponse {
    let bearer = token.map(|token| format!("Bearer {token}"));
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(bearer) = &bearer {
        headers.push(("authorization", bearer.as_str()));
    }
    if body.is_some() {
        headers.push(("content-type", "application/json"));
    }
    let bytes = body
        .map(|value| serde_json::to_vec(value).expect("body serializes"))
        .unwrap_or_default();
    execute_router(router, protocol_request(method, path, &headers, bytes)).await
}

async fn emby_login(router: &Router, username: &str, password: &str) -> (String, i64) {
    let response = send_emby(
        router,
        Method::POST,
        "/Users/AuthenticateByName",
        None,
        Some(&json!({"Username": username, "Pw": password})),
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

async fn abs_admin_token(router: &Router) -> String {
    let response = send_abs(
        router,
        Method::POST,
        "/login",
        None,
        Some(&json!({"username": "admin", "password": ADMIN_PASSWORD})),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "abs login failed: {}",
        response.text()
    );
    response.json()["user"]["token"]
        .as_str()
        .expect("abs login token")
        .to_owned()
}

fn ids_of(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| entry["Id"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn emby_hides_audiobooks_root_and_books_while_abs_serves_them() {
    let fixture = setup_fixture("p8b-root-sep-emby").await;
    let app = &fixture.app;
    let emby = build_emby_app(&app.state);
    let (token, uid) = emby_login(&emby, "admin", ADMIN_PASSWORD).await;
    assert_eq!(uid, fixture.admin_id);
    let emby_token = Some(token.as_str());

    let books_root_id = fixture.books_root.id.to_string();
    let movies_root_id = fixture.movies_root.id.to_string();
    let music_root_id = fixture.music_root.id.to_string();
    let hidden_ids = [fixture.solo_id, fixture.saga_id, fixture.subtitle_book_id];

    // ---- Views：只广告 movies / music，不广告 audiobooks 根目录 ----
    let views = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Views"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(views.status, StatusCode::OK, "views: {}", views.text());
    let views_body = views.json();
    let view_items = views_body["Items"].as_array().expect("views items");
    assert_eq!(views_body["TotalRecordCount"], 2, "views: {views_body}");
    let view_ids = ids_of(view_items);
    assert!(
        view_ids.contains(&movies_root_id),
        "movies root hidden: {views_body}"
    );
    assert!(
        view_ids.contains(&music_root_id),
        "music root hidden: {views_body}"
    );
    assert!(
        !view_ids.contains(&books_root_id),
        "audiobooks root must not be advertised by Emby views: {views_body}"
    );
    assert!(
        view_items
            .iter()
            .all(|view| view["CollectionType"] != "audiobooks"),
        "Emby must not advertise an audiobooks CollectionType: {views_body}"
    );

    // ---- /Items?Recursive=true：默认类型集不含有声书，也不含有声书根的任何条目 ----
    let items = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(items.status, StatusCode::OK, "items: {}", items.text());
    let items_body = items.json();
    let entries = items_body["Items"].as_array().expect("items array");
    assert_eq!(items_body["TotalRecordCount"], 3, "items: {items_body}");
    assert_eq!(entries.len(), 3, "items: {items_body}");
    let entry_ids = ids_of(entries);
    assert!(
        entry_ids.contains(&fixture.movie_id.to_string()),
        "movie hidden: {items_body}"
    );
    assert!(
        entry_ids.contains(&fixture.music_audio_id.to_string()),
        "music Audio must stay visible in Emby: {items_body}"
    );
    for hidden in hidden_ids {
        assert!(
            !entry_ids.contains(&hidden.to_string()),
            "audiobook item {hidden} leaked into Emby Items: {items_body}"
        );
    }
    for child in &fixture.child_ids {
        assert!(
            !entry_ids.contains(&child.to_string()),
            "audiobook Audio child {child} leaked into Emby Items: {items_body}"
        );
    }
    assert!(
        entries.iter().all(|entry| entry["Type"] != "Audiobook"),
        "Emby Items must never contain the Audiobook type: {items_body}"
    );

    // IncludeItemTypes 显式请求 Audiobook 时不得回退到「全部类型」，而是空结果。
    let typed = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true&IncludeItemTypes=Audiobook"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(typed.status, StatusCode::OK);
    let typed_body = typed.json();
    assert_eq!(
        typed_body["TotalRecordCount"], 0,
        "IncludeItemTypes=Audiobook must yield nothing: {typed_body}"
    );
    assert!(
        typed_body["Items"].as_array().is_some_and(Vec::is_empty),
        "IncludeItemTypes=Audiobook must yield no entries: {typed_body}"
    );

    // IncludeItemTypes=Audio 只能命中 music 根目录的 Audio，不能命中有声书根的子条目。
    let audio = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true&IncludeItemTypes=Audio"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(audio.status, StatusCode::OK);
    let audio_body = audio.json();
    assert_eq!(
        audio_body["TotalRecordCount"], 1,
        "only the music Audio may be listed: {audio_body}"
    );
    assert_eq!(
        audio_body["Items"][0]["Id"],
        fixture.music_audio_id.to_string(),
        "audio: {audio_body}"
    );

    // ---- 以有声书根 / Audiobook 条目为 ParentId：与不存在不可区分 ----
    for parent in [
        &books_root_id,
        &fixture.solo_id.to_string(),
        &fixture.saga_id.to_string(),
    ] {
        let by_parent = send_emby(
            &emby,
            Method::GET,
            &format!("/Users/{uid}/Items?ParentId={parent}&Recursive=true"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            by_parent.status,
            StatusCode::NOT_FOUND,
            "ParentId={parent} must be 404: {}",
            by_parent.text()
        );
    }

    // ---- 搜索：有声书标题不匹配；可见标题仍可搜索 ----
    let search = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true&SearchTerm=Book"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(search.status, StatusCode::OK);
    assert_eq!(
        search.json()["TotalRecordCount"],
        0,
        "audiobook titles must not match Emby search: {}",
        search.text()
    );
    let search_visible = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true&SearchTerm=Visible"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(search_visible.status, StatusCode::OK);
    assert_eq!(
        search_visible.json()["TotalRecordCount"],
        3,
        "visible titles must stay searchable: {}",
        search_visible.text()
    );

    // ---- Latest：不含有声书条目及其 Audio 子条目 ----
    let latest = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/Latest"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(latest.status, StatusCode::OK, "latest: {}", latest.text());
    let latest_body = latest.json();
    let latest_items = latest_body.as_array().expect("latest array");
    assert_eq!(latest_items.len(), 3, "latest: {latest_body}");
    let latest_ids = ids_of(latest_items);
    for hidden in hidden_ids {
        assert!(
            !latest_ids.contains(&hidden.to_string()),
            "audiobook item {hidden} leaked into Emby Latest: {latest_body}"
        );
    }
    for child in &fixture.child_ids {
        assert!(
            !latest_ids.contains(&child.to_string()),
            "audiobook Audio child {child} leaked into Emby Latest: {latest_body}"
        );
    }
    assert!(
        latest_items
            .iter()
            .all(|entry| entry["Type"] != "Audiobook"),
        "Emby Latest must never contain the Audiobook type: {latest_body}"
    );

    // ---- Counts：ItemCount / SongCount 不含有声书条目与 Audio 子条目 ----
    let counts = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/Counts"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(counts.status, StatusCode::OK, "counts: {}", counts.text());
    let counts_body = counts.json();
    assert_eq!(counts_body["ItemCount"], 3, "counts: {counts_body}");
    assert_eq!(counts_body["MovieCount"], 1, "counts: {counts_body}");
    assert_eq!(counts_body["AlbumCount"], 1, "counts: {counts_body}");
    assert_eq!(
        counts_body["SongCount"], 1,
        "audiobook Audio children must not be counted as songs: {counts_body}"
    );
    assert_eq!(counts_body["SeriesCount"], 0, "counts: {counts_body}");
    assert_eq!(counts_body["EpisodeCount"], 0, "counts: {counts_body}");
    assert_eq!(counts_body["SeasonCount"], 0, "counts: {counts_body}");

    // ---- 条目详情：有声书条目 404；可见条目仍 200 ----
    for hidden in hidden_ids {
        let detail = send_emby(
            &emby,
            Method::GET,
            &format!("/Users/{uid}/Items/{hidden}"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            detail.status,
            StatusCode::NOT_FOUND,
            "audiobook item {hidden} detail must be 404: {}",
            detail.text()
        );
    }
    let movie_detail = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/{}", fixture.movie_id),
        emby_token,
        None,
    )
    .await;
    assert_eq!(movie_detail.status, StatusCode::OK);
    assert_eq!(movie_detail.json()["Type"], "Movie");
    let album_detail = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/{}", fixture.album_id),
        emby_token,
        None,
    )
    .await;
    assert_eq!(album_detail.status, StatusCode::OK);
    assert_eq!(album_detail.json()["Type"], "MusicAlbum");
    let audio_detail = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/{}", fixture.music_audio_id),
        emby_token,
        None,
    )
    .await;
    assert_eq!(audio_detail.status, StatusCode::OK);
    assert_eq!(audio_detail.json()["Type"], "Audio");

    // ---- PlaybackInfo（GET/POST）：有声书条目 404；可见 Movie 仍可播放 ----
    for hidden in hidden_ids {
        let get_info = send_emby(
            &emby,
            Method::GET,
            &format!("/Items/{hidden}/PlaybackInfo"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            get_info.status,
            StatusCode::NOT_FOUND,
            "PlaybackInfo GET for audiobook {hidden}: {}",
            get_info.text()
        );
        let post_info = send_emby(
            &emby,
            Method::POST,
            &format!("/Items/{hidden}/PlaybackInfo"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            post_info.status,
            StatusCode::NOT_FOUND,
            "PlaybackInfo POST for audiobook {hidden}: {}",
            post_info.text()
        );
    }
    let movie_info = send_emby(
        &emby,
        Method::GET,
        &format!("/Items/{}/PlaybackInfo", fixture.movie_id),
        emby_token,
        None,
    )
    .await;
    assert_eq!(
        movie_info.status,
        StatusCode::OK,
        "movie: {}",
        movie_info.text()
    );
    assert_eq!(movie_info.json()["SupportsDirectPlay"], true);

    // ---- 直连流：/Audio、/Videos、/universal 与 /Videos/{id}/stream.<ext> 一律 404 ----
    for hidden in hidden_ids {
        for path in [
            format!("/Audio/{hidden}/stream"),
            format!("/Audio/{hidden}/universal"),
            format!("/Videos/{hidden}/stream"),
            format!("/Videos/{hidden}/stream.m4b"),
        ] {
            let stream = send_emby(&emby, Method::GET, &path, emby_token, None).await;
            assert_eq!(
                stream.status,
                StatusCode::NOT_FOUND,
                "GET {path} must be 404: {}",
                stream.text()
            );
            let head = send_emby(&emby, Method::HEAD, &path, emby_token, None).await;
            assert_eq!(
                head.status,
                StatusCode::NOT_FOUND,
                "HEAD {path} must be 404"
            );
        }
    }

    // ---- 封面：有声书带本地封面，但 Emby 仍必须 404 ----
    for hidden in hidden_ids {
        let image = send_emby(
            &emby,
            Method::GET,
            &format!("/Items/{hidden}/Images/Primary"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            image.status,
            StatusCode::NOT_FOUND,
            "audiobook image for {hidden} must be 404: {}",
            image.text()
        );
    }

    // ---- 外挂字幕：有声书条目上的字幕端点同样 404 ----
    let subtitles = send_emby(
        &emby,
        Method::GET,
        &format!(
            "/Videos/{0}/{0}/Subtitles/0/Stream.srt",
            fixture.subtitle_book_id
        ),
        emby_token,
        None,
    )
    .await;
    assert_eq!(
        subtitles.status,
        StatusCode::NOT_FOUND,
        "audiobook subtitles must be 404: {}",
        subtitles.text()
    );

    // ---- 进度上报 / 已播放状态：有声书条目一律 404 且不落库 ----
    let progress = json!({"ItemId": fixture.solo_id, "PositionTicks": 1_000});
    for path in [
        "/Sessions/Playing",
        "/Sessions/Playing/Progress",
        "/Sessions/Playing/Stopped",
    ] {
        let report = send_emby(&emby, Method::POST, path, emby_token, Some(&progress)).await;
        assert_eq!(
            report.status,
            StatusCode::NOT_FOUND,
            "POST {path} for an audiobook must be 404: {}",
            report.text()
        );
    }
    let mark_path = format!("/Users/{uid}/PlayedItems/{}", fixture.solo_id);
    let mark = send_emby(&emby, Method::POST, &mark_path, emby_token, None).await;
    assert_eq!(
        mark.status,
        StatusCode::NOT_FOUND,
        "mark played for an audiobook must be 404: {}",
        mark.text()
    );
    let unmark = send_emby(&emby, Method::DELETE, &mark_path, emby_token, None).await;
    assert_eq!(
        unmark.status,
        StatusCode::NOT_FOUND,
        "unmark played for an audiobook must be 404: {}",
        unmark.text()
    );
    assert!(
        app.state
            .play_states
            .get(uid, fixture.solo_id)
            .await
            .expect("play state lookup")
            .is_none(),
        "rejected audiobook progress must not persist any play state"
    );

    // ---- Resume：即便存储里已有有声书条目与 Audio 子条目的进度，Emby 也不得返回 ----
    app.state
        .play_states
        .upsert_progress(uid, fixture.solo_id, Some(5_000))
        .await
        .expect("seed audiobook progress");
    app.state
        .play_states
        .upsert_progress(uid, fixture.child_ids[0], Some(5_000))
        .await
        .expect("seed audiobook child progress");
    app.state
        .play_states
        .upsert_progress(uid, fixture.movie_id, Some(5_000))
        .await
        .expect("seed movie progress");
    app.state
        .play_states
        .upsert_progress(uid, fixture.music_audio_id, Some(5_000))
        .await
        .expect("seed music audio progress");
    let resume = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/Resume"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(resume.status, StatusCode::OK, "resume: {}", resume.text());
    let resume_body = resume.json();
    let resume_items = resume_body["Items"].as_array().expect("resume items");
    assert_eq!(resume_body["TotalRecordCount"], 2, "resume: {resume_body}");
    let resume_ids = ids_of(resume_items);
    assert!(
        resume_ids.contains(&fixture.movie_id.to_string()),
        "movie missing from resume: {resume_body}"
    );
    assert!(
        resume_ids.contains(&fixture.music_audio_id.to_string()),
        "music Audio missing from resume: {resume_body}"
    );
    for hidden in [fixture.solo_id, fixture.child_ids[0]] {
        assert!(
            !resume_ids.contains(&hidden.to_string()),
            "audiobook progress {hidden} leaked into Emby Resume: {resume_body}"
        );
    }
    assert!(
        resume_items
            .iter()
            .all(|entry| entry["Type"] != "Audiobook"),
        "Emby Resume must never contain the Audiobook type: {resume_body}"
    );

    // ---- 同一根目录与同一本书在 Audiobookshelf 协议面照常可用 ----
    let abs = build_abs_app(&app.state);
    let abs_token = abs_admin_token(&abs).await;
    let libraries = send_abs(&abs, Method::GET, "/api/libraries", Some(&abs_token), None).await;
    assert_eq!(
        libraries.status,
        StatusCode::OK,
        "libraries: {}",
        libraries.text()
    );
    let libraries_body = libraries.json();
    let list = libraries_body["libraries"]
        .as_array()
        .expect("abs libraries");
    assert_eq!(
        list.len(),
        1,
        "ABS must only expose the audiobooks root: {libraries_body}"
    );
    let books_entry = list
        .iter()
        .find(|library| library["id"].as_str() == Some(books_root_id.as_str()))
        .unwrap_or_else(|| panic!("audiobooks root missing from ABS libraries: {libraries_body}"));
    assert_eq!(books_entry["name"], "Audiobooks");
    assert_eq!(books_entry["mediaType"], "book");
    assert!(
        list.iter()
            .all(|library| library["id"].as_str() != Some(movies_root_id.as_str())),
        "ABS must not expose the movies root: {libraries_body}"
    );
    assert!(
        list.iter()
            .all(|library| library["id"].as_str() != Some(music_root_id.as_str())),
        "ABS must not expose the music root: {libraries_body}"
    );

    let abs_items = send_abs(
        &abs,
        Method::GET,
        &format!("/api/libraries/{}/items", fixture.books_root.id),
        Some(&abs_token),
        None,
    )
    .await;
    assert_eq!(
        abs_items.status,
        StatusCode::OK,
        "abs items: {}",
        abs_items.text()
    );
    let abs_body = abs_items.json();
    let results = abs_body["results"].as_array().expect("abs results");
    let solo_text = fixture.solo_id.to_string();
    let solo_entry = results
        .iter()
        .find(|entry| entry["id"].as_str() == Some(solo_text.as_str()))
        .unwrap_or_else(|| panic!("book missing from ABS library items: {abs_body}"));
    assert_eq!(solo_entry["mediaType"], "book");
    assert_eq!(solo_entry["media"]["metadata"]["title"], "Book");
    let saga_text = fixture.saga_id.to_string();
    assert!(
        results
            .iter()
            .any(|entry| entry["id"].as_str() == Some(saga_text.as_str())),
        "folder book missing from ABS library items: {abs_body}"
    );
}

#[tokio::test]
async fn emby_hides_audio_children_of_audiobooks_roots_everywhere() {
    let fixture = setup_fixture("p8b-root-sep-children").await;
    let app = &fixture.app;
    let emby = build_emby_app(&app.state);
    let (token, uid) = emby_login(&emby, "admin", ADMIN_PASSWORD).await;
    let emby_token = Some(token.as_str());
    let child_id = fixture.child_ids[0];

    // ---- 列表 / 搜索 / 计数 / Latest 均不含有声书根下的 Audio 子条目 ----
    let items = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(items.status, StatusCode::OK, "items: {}", items.text());
    let items_body = items.json();
    let entries = items_body["Items"].as_array().expect("items array");
    assert_eq!(items_body["TotalRecordCount"], 3, "items: {items_body}");
    let entry_ids = ids_of(entries);
    for child in &fixture.child_ids {
        assert!(
            !entry_ids.contains(&child.to_string()),
            "audiobook Audio child {child} leaked into Emby Items: {items_body}"
        );
    }
    assert!(entry_ids.contains(&fixture.music_audio_id.to_string()));

    let typed = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true&IncludeItemTypes=Audio"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(typed.status, StatusCode::OK);
    let typed_body = typed.json();
    assert_eq!(
        typed_body["TotalRecordCount"], 1,
        "IncludeItemTypes=Audio must only match the music Audio: {typed_body}"
    );
    assert_eq!(
        typed_body["Items"][0]["Id"],
        fixture.music_audio_id.to_string()
    );

    let search = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items?Recursive=true&SearchTerm=Part"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(search.status, StatusCode::OK);
    assert_eq!(
        search.json()["TotalRecordCount"],
        0,
        "audiobook track titles must not match Emby search: {}",
        search.text()
    );

    let latest = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/Latest"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(latest.status, StatusCode::OK);
    let latest_body = latest.json();
    let latest_items = latest_body.as_array().expect("latest array");
    let latest_ids = ids_of(latest_items);
    for child in &fixture.child_ids {
        assert!(
            !latest_ids.contains(&child.to_string()),
            "audiobook Audio child {child} leaked into Emby Latest: {latest_body}"
        );
    }

    let counts = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/Counts"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(counts.status, StatusCode::OK);
    let counts_body = counts.json();
    assert_eq!(counts_body["ItemCount"], 3, "counts: {counts_body}");
    assert_eq!(counts_body["SongCount"], 1, "counts: {counts_body}");

    // ---- 以有声书 / 有声书根为 ParentId：404 ----
    for parent in [fixture.saga_id, fixture.books_root.id] {
        let by_parent = send_emby(
            &emby,
            Method::GET,
            &format!("/Users/{uid}/Items?ParentId={parent}&Recursive=true"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            by_parent.status,
            StatusCode::NOT_FOUND,
            "ParentId={parent} must be 404: {}",
            by_parent.text()
        );
    }

    // ---- 子条目详情 / PlaybackInfo / 直连流 / 封面：全部 404 ----
    for child in &fixture.child_ids {
        let detail = send_emby(
            &emby,
            Method::GET,
            &format!("/Users/{uid}/Items/{child}"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            detail.status,
            StatusCode::NOT_FOUND,
            "Audio child {child} detail must be 404: {}",
            detail.text()
        );

        let get_info = send_emby(
            &emby,
            Method::GET,
            &format!("/Items/{child}/PlaybackInfo"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            get_info.status,
            StatusCode::NOT_FOUND,
            "PlaybackInfo GET for Audio child {child}: {}",
            get_info.text()
        );
        let post_info = send_emby(
            &emby,
            Method::POST,
            &format!("/Items/{child}/PlaybackInfo"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            post_info.status,
            StatusCode::NOT_FOUND,
            "PlaybackInfo POST for Audio child {child}: {}",
            post_info.text()
        );

        for path in [
            format!("/Audio/{child}/stream"),
            format!("/Audio/{child}/universal"),
            format!("/Videos/{child}/stream"),
        ] {
            let stream = send_emby(&emby, Method::GET, &path, emby_token, None).await;
            assert_eq!(
                stream.status,
                StatusCode::NOT_FOUND,
                "GET {path} must be 404: {}",
                stream.text()
            );
        }

        let image = send_emby(
            &emby,
            Method::GET,
            &format!("/Items/{child}/Images/Primary"),
            emby_token,
            None,
        )
        .await;
        assert_eq!(
            image.status,
            StatusCode::NOT_FOUND,
            "Audio child {child} image must be 404: {}",
            image.text()
        );
    }

    // ---- 进度上报 / 已播放状态：Audio 子条目一律 404 且不落库 ----
    let progress = json!({"ItemId": child_id, "PositionTicks": 2_000});
    for path in [
        "/Sessions/Playing",
        "/Sessions/Playing/Progress",
        "/Sessions/Playing/Stopped",
    ] {
        let report = send_emby(&emby, Method::POST, path, emby_token, Some(&progress)).await;
        assert_eq!(
            report.status,
            StatusCode::NOT_FOUND,
            "POST {path} for an audiobook Audio child must be 404: {}",
            report.text()
        );
    }
    let mark_path = format!("/Users/{uid}/PlayedItems/{child_id}");
    let mark = send_emby(&emby, Method::POST, &mark_path, emby_token, None).await;
    assert_eq!(
        mark.status,
        StatusCode::NOT_FOUND,
        "mark played for an audiobook Audio child must be 404: {}",
        mark.text()
    );
    let unmark = send_emby(&emby, Method::DELETE, &mark_path, emby_token, None).await;
    assert_eq!(
        unmark.status,
        StatusCode::NOT_FOUND,
        "unmark played for an audiobook Audio child must be 404: {}",
        unmark.text()
    );
    assert!(
        app.state
            .play_states
            .get(uid, child_id)
            .await
            .expect("play state lookup")
            .is_none(),
        "rejected Audio child progress must not persist any play state"
    );

    // ---- Resume：Audio 子条目的进度绝不出现；可见根目录的 Audio 仍照常续播 ----
    app.state
        .play_states
        .upsert_progress(uid, child_id, Some(5_000))
        .await
        .expect("seed audiobook child progress");
    app.state
        .play_states
        .upsert_progress(uid, fixture.movie_id, Some(5_000))
        .await
        .expect("seed movie progress");
    let resume = send_emby(
        &emby,
        Method::GET,
        &format!("/Users/{uid}/Items/Resume"),
        emby_token,
        None,
    )
    .await;
    assert_eq!(resume.status, StatusCode::OK, "resume: {}", resume.text());
    let resume_body = resume.json();
    let resume_items = resume_body["Items"].as_array().expect("resume items");
    assert_eq!(resume_body["TotalRecordCount"], 1, "resume: {resume_body}");
    assert_eq!(resume_items[0]["Id"], fixture.movie_id.to_string());
    for child in &fixture.child_ids {
        assert!(
            !ids_of(resume_items).contains(&child.to_string()),
            "audiobook Audio child {child} leaked into Emby Resume: {resume_body}"
        );
    }

    // ---- Audiobookshelf 侧：同一根目录的 Audio 子条目（3 条音轨）照常提供 ----
    let abs = build_abs_app(&app.state);
    let abs_token = abs_admin_token(&abs).await;
    let abs_items = send_abs(
        &abs,
        Method::GET,
        &format!("/api/libraries/{}/items", fixture.books_root.id),
        Some(&abs_token),
        None,
    )
    .await;
    assert_eq!(
        abs_items.status,
        StatusCode::OK,
        "abs items: {}",
        abs_items.text()
    );
    let abs_body = abs_items.json();
    let results = abs_body["results"].as_array().expect("abs results");
    let saga_text = fixture.saga_id.to_string();
    let saga_entry = results
        .iter()
        .find(|entry| entry["id"].as_str() == Some(saga_text.as_str()))
        .unwrap_or_else(|| panic!("folder book missing from ABS library items: {abs_body}"));
    assert_eq!(
        saga_entry["media"]["numTracks"], 3,
        "ABS must still serve all three Audio children of the folder book: {saga_entry}"
    );
    assert_eq!(saga_entry["media"]["metadata"]["title"], "Saga");
}
