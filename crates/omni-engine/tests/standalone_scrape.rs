//! 独立原地影视刮削服务集成测试：本地 mock TMDB / 图片服务 + 临时媒体库根目录。

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::Harness;
use omni_clients::{ScraperConfig, TmdbConfig};
use omni_core::MediaType;
use omni_engine::{ScrapeError, ScrapeOptions, ScrapeService};
use omni_storage::{
    LibraryRepo, LibraryRoot, LibraryRootKind, NewLibraryRoot, OverwriteMode, TransferMode,
};
use serde_json::{Value, json};

const JPEG_BYTES: &[u8] = b"\xFF\xD8\xFF\xE0mock-jpeg-poster";
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1A\nmock-png-fanart";

#[derive(Clone)]
struct Mock {
    base: String,
    poster_hits: Arc<AtomicUsize>,
    fanart_hits: Arc<AtomicUsize>,
}

fn movie_json(
    id: u64,
    title: &str,
    original_title: &str,
    date: &str,
    _base: &str,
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
    let result = movie_json(
        550,
        "Fight Club",
        "Fight Club Original",
        "1999-10-15",
        &mock.base,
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
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [tv_json(1396, &mock.base)]
    }))
}

async fn mock_movie(State(mock): State<Mock>, AxumPath(id): AxumPath<String>) -> Response {
    let poster = Some(format!("{}/poster.jpg", mock.base));
    let backdrop = Some(format!("{}/fanart.jpg", mock.base));
    let value = match id.as_str() {
        "550" => movie_json(
            550,
            "Fight Club",
            "Fight Club Original",
            "1999-10-15",
            &mock.base,
            poster,
            backdrop,
        ),
        "603" => movie_json(
            603,
            "The Matrix",
            "The Matrix Original",
            "1999-03-31",
            &mock.base,
            poster,
            backdrop,
        ),
        "777" => movie_json(
            777,
            "Bad Poster",
            "Bad Poster Original",
            "2020-01-01",
            &mock.base,
            Some(format!("{}/html.jpg", mock.base)),
            backdrop,
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(value).into_response()
}

async fn mock_tv(State(mock): State<Mock>, AxumPath(id): AxumPath<String>) -> Response {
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

async fn mock_html() -> Response {
    Bytes::from_static(b"<html><body>not an image</body></html>").into_response()
}

async fn spawn_mock() -> (SocketAddr, Mock) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock listener binds");
    let addr = listener.local_addr().expect("mock addr");
    let mock = Mock {
        base: format!("http://{addr}"),
        poster_hits: Arc::new(AtomicUsize::new(0)),
        fanart_hits: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route("/search/movie", get(mock_search_movie))
        .route("/search/tv", get(mock_search_tv))
        .route("/movie/{id}", get(mock_movie))
        .route("/tv/{id}", get(mock_tv))
        .route("/poster.jpg", get(mock_poster))
        .route("/fanart.jpg", get(mock_fanart))
        .route("/html.jpg", get(mock_html))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, mock)
}

fn scraper_config(addr: SocketAddr) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{addr}"),
            api_key: Some("scrape-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    }
}

async fn setup(label: &str) -> (HarnessHolder, Mock, LibraryRepo, ScrapeService) {
    let (addr, mock) = spawn_mock().await;
    let harness = Harness::new(label, scraper_config(addr)).await;
    let library = LibraryRepo::new(harness.db.pool().clone());
    let service = ScrapeService::new(
        library.clone(),
        harness.watch.clone(),
        harness.scraper.clone(),
        harness.http.clone(),
    )
    .with_private_artwork_for_tests();
    (HarnessHolder(harness), mock, library, service)
}

struct HarnessHolder(Harness);

impl std::ops::Deref for HarnessHolder {
    type Target = Harness;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn root_dir(harness: &Harness, name: &str) -> PathBuf {
    let dir = harness.root().join(name);
    std::fs::create_dir_all(&dir).expect("root dir creates");
    std::fs::canonicalize(&dir).expect("root canonicalizes")
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent creates");
    }
    std::fs::write(path, bytes).expect("file writes");
}

async fn create_root(
    library: &LibraryRepo,
    name: &str,
    kind: LibraryRootKind,
    dir: &Path,
    enabled: bool,
) -> LibraryRoot {
    library
        .create_root(&NewLibraryRoot {
            name: name.to_owned(),
            kind,
            path: dir.to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled,
        })
        .await
        .expect("library root creates")
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn movie_scrape_writes_nfo_poster_and_fanart() {
    let (harness, mock, library, service) = setup("scrape-movie").await;
    let root = root_dir(&harness, "movies");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");

    let report = service
        .scrape_path(&path_str(&movie), ScrapeOptions::default())
        .await
        .expect("movie scrapes");
    assert!(!report.dry_run);
    assert_eq!(report.root_id, Some(root_record.id));
    assert_eq!(report.target_path, "Fight Club (1999).mkv");
    assert_eq!(report.total_scanned, 1);
    assert_eq!(report.scraped, 1);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.failed, 0);
    assert_eq!(report.nfo_written_count, 1);
    assert_eq!(report.artwork_written_count, 2);
    assert!(!report.rescanned);
    assert!(!report.truncated);
    let item = &report.items[0];
    assert_eq!(item.relative_path, "Fight Club (1999).mkv");
    assert_eq!(item.status, "scraped");
    assert_eq!(item.media_type, MediaType::Movie);
    assert_eq!(item.title.as_deref(), Some("Fight Club"));
    assert_eq!(item.year.as_deref(), Some("1999"));
    assert_eq!(item.tmdb_id, Some(550));
    assert_eq!(item.season, None);
    assert_eq!(item.episode, None);
    assert!(item.nfo_written);
    assert!(!item.tvshow_nfo_written);
    assert!(item.poster_written);
    assert!(item.fanart_written);
    assert_eq_none(&item.error);

    let nfo = root.join("Fight Club (1999).nfo");
    let nfo_bytes = std::fs::read(&nfo).expect("nfo exists");
    let xml = String::from_utf8(nfo_bytes.clone()).expect("nfo utf8");
    assert!(xml.contains("<movie>"));
    assert!(xml.contains("<title>Fight Club</title>"));
    assert!(xml.contains("<tmdbid>550</tmdbid>"));
    assert!(xml.contains("<uniqueid type=\"tmdb\" default=\"true\">550</uniqueid>"));
    let parsed = omni_emby::parse_nfo_bytes(&nfo_bytes);
    assert_eq!(parsed.title.as_deref(), Some("Fight Club"));
    assert_eq!(parsed.year, Some(1999));
    assert_eq!(parsed.tmdb_id.as_deref(), Some("550"));
    assert_eq!(
        std::fs::read(root.join("poster.jpg")).expect("poster exists"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(root.join("fanart.jpg")).expect("fanart exists"),
        PNG_BYTES
    );
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 1);
}

fn assert_eq_none(value: &Option<String>) {
    assert!(value.is_none());
}

#[tokio::test]
async fn tv_season_scrape_writes_tvshow_nfo_once_and_show_artwork() {
    let (harness, mock, library, service) = setup("scrape-tv").await;
    let root = root_dir(&harness, "tv");
    let root_record =
        create_root(&library, "TV Shows", LibraryRootKind::TvShows, &root, true).await;
    let show = root.join("Breaking Bad (2008)");
    let season = show.join("Season 01");
    write_file(&season.join("Breaking Bad S01E01.mkv"), b"ep1");
    write_file(&season.join("Breaking Bad S01E02.mkv"), b"ep2");

    let report = service
        .scrape_path(&path_str(&root), ScrapeOptions::default())
        .await
        .expect("tv scrapes");
    assert_eq!(report.root_id, Some(root_record.id));
    assert_eq!(report.target_path, "TV Shows");
    assert_eq!(report.total_scanned, 2);
    assert_eq!(report.scraped, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(report.nfo_written_count, 3);
    assert_eq!(report.artwork_written_count, 2);
    assert!(show.join("tvshow.nfo").is_file());
    assert!(show.join("poster.jpg").is_file());
    assert!(show.join("fanart.jpg").is_file());
    assert!(!season.join("poster.jpg").exists());
    assert!(!season.join("fanart.jpg").exists());
    assert!(!show.join("Season 01").join("tvshow.nfo").exists());
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 1);

    let tvshow_bytes = std::fs::read(show.join("tvshow.nfo")).expect("tvshow nfo exists");
    let parsed = omni_emby::parse_nfo_bytes(&tvshow_bytes);
    assert_eq!(parsed.title.as_deref(), Some("Breaking Bad"));
    assert_eq!(
        parsed.original_title.as_deref(),
        Some("Breaking Bad Original")
    );
    assert_eq!(parsed.year, Some(2008));
    assert_eq!(parsed.tmdb_id.as_deref(), Some("1396"));
    assert_eq!(
        parsed.plot.as_deref(),
        Some("A chemistry teacher turns to crime")
    );
    let xml = String::from_utf8(tvshow_bytes).expect("tvshow utf8");
    assert!(xml.contains("<tvshow>"));
    assert!(xml.contains("<uniqueid type=\"tmdb\" default=\"true\">1396</uniqueid>"));
    assert!(xml.contains("<rating>8.9</rating>"));
    assert!(xml.contains("<genre>Drama</genre>"));

    let episodes: Vec<_> = report
        .items
        .iter()
        .filter(|item| item.media_type == MediaType::Tv)
        .collect();
    assert_eq!(episodes.len(), 2);
    assert_eq!(episodes[0].season, Some(1));
    assert_eq!(episodes[1].season, Some(1));
    let mut numbers: Vec<_> = episodes.iter().filter_map(|item| item.episode).collect();
    numbers.sort_unstable();
    assert_eq!(numbers, vec![1, 2]);
    for item in &episodes {
        assert_eq!(item.status, "scraped");
        assert!(item.nfo_written);
        assert_eq!(item.title.as_deref(), Some("Breaking Bad"));
        assert_eq!(item.year.as_deref(), Some("2008"));
        assert_eq!(item.tmdb_id, Some(1396));
    }
    assert_eq!(
        episodes
            .iter()
            .filter(|item| item.tvshow_nfo_written)
            .count(),
        1
    );
    assert_eq!(
        episodes.iter().filter(|item| item.poster_written).count(),
        1
    );
    assert_eq!(
        episodes.iter().filter(|item| item.fanart_written).count(),
        1
    );
    assert!(season.join("Breaking Bad S01E01.nfo").is_file());
    assert!(season.join("Breaking Bad S01E02.nfo").is_file());
    let episode_nfo = omni_emby::parse_nfo_bytes(
        &std::fs::read(season.join("Breaking Bad S01E01.nfo")).expect("episode nfo exists"),
    );
    assert_eq!(episode_nfo.season, Some(1));
    assert_eq!(episode_nfo.episode, Some(1));
    assert_eq!(episode_nfo.title.as_deref(), Some("Breaking Bad S01E01"));
}

#[tokio::test]
async fn season_dir_directly_under_root_does_not_escape_root() {
    let (harness, _mock, library, service) = setup("scrape-tv-root-season").await;
    let root = root_dir(&harness, "tv");
    create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let season = root.join("Season 01");
    write_file(&season.join("Show S01E01.mkv"), b"ep1");

    let report = service
        .scrape_path(&path_str(&root), ScrapeOptions::default())
        .await
        .expect("tv scrapes");
    assert_eq!(report.total_scanned, 1);
    assert_eq!(report.scraped, 1);
    assert!(season.join("tvshow.nfo").is_file());
    assert!(season.join("poster.jpg").is_file());
    assert!(season.join("fanart.jpg").is_file());
    assert!(!root.parent().expect("parent").join("tvshow.nfo").exists());
    assert!(!root.parent().expect("parent").join("poster.jpg").exists());
}

#[tokio::test]
async fn dry_run_returns_full_preview_without_writing_anything() {
    let (harness, _mock, library, service) = setup("scrape-dry-run").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video");

    let report = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                dry_run: true,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("dry run succeeds");
    assert!(report.dry_run);
    assert_eq!(report.total_scanned, 1);
    assert_eq!(report.scraped, 0);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.failed, 0);
    assert_eq!(report.nfo_written_count, 0);
    assert_eq!(report.artwork_written_count, 0);
    let item = &report.items[0];
    assert_eq!(item.status, "preview");
    assert_eq!(item.title.as_deref(), Some("Fight Club"));
    assert_eq!(item.year.as_deref(), Some("1999"));
    assert_eq!(item.tmdb_id, Some(550));
    assert!(!item.nfo_written);
    assert!(!item.tvshow_nfo_written);
    assert!(!item.poster_written);
    assert!(!item.fanart_written);
    assert!(!root.join("Fight Club (1999).nfo").exists());
    assert!(!root.join("poster.jpg").exists());
    assert!(!root.join("fanart.jpg").exists());
}

#[tokio::test]
async fn overwrite_flags_control_existing_nfo_and_artwork() {
    let (harness, _mock, library, service) = setup("scrape-overwrite").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video");
    let real_nfo = root.join("Fight Club (1999).nfo");
    write_file(&real_nfo, b"OLD-NFO");
    write_file(&root.join("poster.jpg"), b"OLD-POSTER");
    write_file(&root.join("fanart.jpg"), b"OLD-FANART");

    let skipped = service
        .scrape_path(&path_str(&movie), ScrapeOptions::default())
        .await
        .expect("skip existing");
    assert_eq!(skipped.skipped, 1);
    assert_eq!(skipped.scraped, 0);
    assert_eq!(skipped.nfo_written_count, 0);
    assert_eq!(skipped.artwork_written_count, 0);
    let item = &skipped.items[0];
    assert_eq!(item.status, "skipped");
    assert!(!item.nfo_written);
    assert!(!item.poster_written);
    assert!(!item.fanart_written);
    assert_eq!(std::fs::read(&real_nfo).expect("old nfo"), b"OLD-NFO");
    assert_eq!(
        std::fs::read(root.join("poster.jpg")).expect("old poster"),
        b"OLD-POSTER"
    );
    assert_eq!(
        std::fs::read(root.join("fanart.jpg")).expect("old fanart"),
        b"OLD-FANART"
    );

    let overwritten = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                overwrite_nfo: true,
                overwrite_artwork: true,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("overwrite existing");
    assert_eq!(overwritten.scraped, 1);
    assert_eq!(overwritten.nfo_written_count, 1);
    assert_eq!(overwritten.artwork_written_count, 2);
    let item = &overwritten.items[0];
    assert_eq!(item.status, "scraped");
    assert!(item.nfo_written);
    assert!(item.poster_written);
    assert!(item.fanart_written);
    let new_nfo = std::fs::read(&real_nfo).expect("new nfo");
    assert_ne!(new_nfo, b"OLD-NFO");
    assert!(
        String::from_utf8(new_nfo)
            .expect("utf8")
            .contains("<title>Fight Club</title>")
    );
    assert_eq!(
        std::fs::read(root.join("poster.jpg")).expect("new poster"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(root.join("fanart.jpg")).expect("new fanart"),
        PNG_BYTES
    );
}

#[tokio::test]
async fn tmdb_id_correction_works_for_single_movie_and_rejects_multiple_movies_or_shows() {
    let (harness, _mock, library, service) = setup("scrape-tmdb-id").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let dir_a = root.join("Movie A (1999)");
    let dir_b = root.join("Movie B (2000)");
    let file_a = dir_a.join("Movie A.mkv");
    let file_b = dir_b.join("Movie B.mkv");
    write_file(&file_a, b"a");
    write_file(&file_b, b"b");

    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                tmdb_id: Some(603),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("multiple movies rejected");
    match error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!dir_a.join("Movie A.nfo").exists());
    assert!(!dir_b.join("Movie B.nfo").exists());

    let corrected = service
        .scrape_path(
            &path_str(&file_b),
            ScrapeOptions {
                tmdb_id: Some(603),
                media_type: Some(MediaType::Movie),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("single movie correction succeeds");
    let item = &corrected.items[0];
    assert_eq!(item.status, "scraped");
    assert_eq!(item.title.as_deref(), Some("The Matrix"));
    assert_eq!(item.tmdb_id, Some(603));
    let nfo =
        omni_emby::parse_nfo_bytes(&std::fs::read(dir_b.join("Movie B.nfo")).expect("nfo written"));
    assert_eq!(nfo.title.as_deref(), Some("The Matrix"));
    assert_eq!(nfo.tmdb_id.as_deref(), Some("603"));

    let zero = service
        .scrape_path(
            &path_str(&file_b),
            ScrapeOptions {
                tmdb_id: Some(0),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("zero tmdb id rejected");
    match zero {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }

    let tv_root = root_dir(&harness, "tv-multi");
    create_root(&library, "TV", LibraryRootKind::TvShows, &tv_root, true).await;
    write_file(&tv_root.join("Show A/Season 01/Show A S01E01.mkv"), b"a");
    write_file(&tv_root.join("Show B/Season 01/Show B S01E01.mkv"), b"b");
    let tv_error = service
        .scrape_path(
            &path_str(&tv_root),
            ScrapeOptions {
                tmdb_id: Some(1396),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("multiple shows rejected");
    match tv_error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!tv_root.join("Show A/tvshow.nfo").exists());
    assert!(!tv_root.join("Show B/tvshow.nfo").exists());

    let single_show = tv_root.join("Show A");
    let single = service
        .scrape_path(
            &path_str(&single_show),
            ScrapeOptions {
                tmdb_id: Some(1396),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("single show tmdb id succeeds");
    assert_eq!(single.scraped, 1);
    assert_eq!(single.nfo_written_count, 2);
    assert!(single_show.join("tvshow.nfo").is_file());
    assert_eq!(single.items[0].title.as_deref(), Some("Breaking Bad"));
    assert_eq!(single.items[0].tmdb_id, Some(1396));
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_targets_and_preplanted_symlink_outputs_are_rejected() {
    use std::os::unix::fs::symlink;

    let (harness, _mock, library, service) = setup("scrape-symlink").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;

    let outside_dir = harness.root().join("outside");
    std::fs::create_dir_all(&outside_dir).expect("outside dir");
    let outside_video = outside_dir.join("Outside (1999).mkv");
    write_file(&outside_video, b"outside-video");
    let link_video = root.join("Link (1999).mkv");
    symlink(&outside_video, &link_video).expect("symlink video");
    let error = service
        .scrape_path(&path_str(&link_video), ScrapeOptions::default())
        .await
        .expect_err("symlink video rejected");
    assert!(matches!(error, ScrapeError::Forbidden(_)));
    assert!(!outside_dir.join("Outside (1999).nfo").exists());
    assert!(!outside_dir.join("poster.jpg").exists());

    let linked_show = harness.root().join("outside-show");
    write_file(&linked_show.join("Season 01/Outside S01E01.mkv"), b"ep");
    symlink(&linked_show, root.join("Linked Show")).expect("symlink show");
    let scan = service
        .scrape_path(&path_str(&root), ScrapeOptions::default())
        .await
        .expect("directory scan skips symlink dir");
    assert_eq!(scan.total_scanned, 0);
    assert!(!linked_show.join("tvshow.nfo").exists());
    assert!(!linked_show.join("poster.jpg").exists());

    let nfo_dir = root.join("Symlink NFO (1999)");
    write_file(&nfo_dir.join("Symlink NFO (1999).mkv"), b"v");
    let outside_nfo = harness.root().join("outside-target.nfo");
    write_file(&outside_nfo, b"OUTSIDE-NFO");
    let linked_nfo = nfo_dir.join("Symlink NFO (1999).nfo");
    symlink(&outside_nfo, &linked_nfo).expect("symlink nfo");
    let report = service
        .scrape_path(&path_str(&nfo_dir), ScrapeOptions::default())
        .await
        .expect("scrape reports failure");
    assert_eq!(report.failed, 1);
    let item = &report.items[0];
    assert_eq!(item.status, "failed");
    assert!(!item.nfo_written);
    assert!(
        item.error
            .as_deref()
            .unwrap_or_default()
            .contains("符号链接")
    );
    assert_eq!(
        std::fs::read(&outside_nfo).expect("outside nfo"),
        b"OUTSIDE-NFO"
    );
    assert!(
        std::fs::symlink_metadata(&linked_nfo)
            .expect("nfo metadata")
            .file_type()
            .is_symlink()
    );

    let poster_dir = root.join("Symlink Poster (1999)");
    write_file(&poster_dir.join("Symlink Poster (1999).mkv"), b"v");
    let outside_poster = harness.root().join("outside-poster.jpg");
    write_file(&outside_poster, b"OUTSIDE-POSTER");
    let linked_poster = poster_dir.join("poster.jpg");
    symlink(&outside_poster, &linked_poster).expect("symlink poster");
    let report = service
        .scrape_path(&path_str(&poster_dir), ScrapeOptions::default())
        .await
        .expect("scrape reports failure");
    assert_eq!(report.failed, 1);
    let item = &report.items[0];
    assert_eq!(item.status, "failed");
    assert!(!item.poster_written);
    assert!(
        item.error
            .as_deref()
            .unwrap_or_default()
            .contains("符号链接")
    );
    assert_eq!(
        std::fs::read(&outside_poster).expect("outside poster"),
        b"OUTSIDE-POSTER"
    );
}

#[tokio::test]
async fn html_poster_response_is_rejected_without_writing() {
    let (harness, _mock, library, service) = setup("scrape-html").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let dir = root.join("Bad Poster (2020)");
    let movie = dir.join("Bad Poster (2020).mkv");
    write_file(&movie, b"v");

    let report = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                tmdb_id: Some(777),
                media_type: Some(MediaType::Movie),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("scrape reports item failure");
    assert_eq!(report.failed, 1);
    let item = &report.items[0];
    assert_eq!(item.status, "failed");
    assert!(!item.poster_written);
    assert!(item.error.as_deref().unwrap_or_default().contains("图片"));
    assert!(!dir.join("poster.jpg").exists());
    assert!(dir.join("Bad Poster (2020).nfo").is_file());
}

#[tokio::test]
async fn path_validation_watch_targets_disabled_and_music_roots() {
    let (harness, _mock, library, service) = setup("scrape-paths").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"v");

    let parent_escape = format!("{}/../escape.mkv", path_str(&root));
    let nul = format!("{}\0evil.mkv", path_str(&root));
    for bad in [
        "relative.mkv".to_owned(),
        parent_escape,
        nul,
        "//server/share/movie.mkv".to_owned(),
    ] {
        let error = service
            .scrape_path(&bad, ScrapeOptions::default())
            .await
            .expect_err("invalid path rejected");
        assert!(
            matches!(error, ScrapeError::InvalidInput { .. }),
            "{bad}: {error:?}"
        );
    }

    let outside = harness.root().join("outside.mkv");
    write_file(&outside, b"v");
    let error = service
        .scrape_path(&path_str(&outside), ScrapeOptions::default())
        .await
        .expect_err("outside rejected");
    assert!(matches!(error, ScrapeError::Forbidden(_)));

    let disabled = root_dir(&harness, "disabled");
    create_root(
        &library,
        "Disabled",
        LibraryRootKind::Movies,
        &disabled,
        false,
    )
    .await;
    let disabled_movie = disabled.join("Fight Club (1999).mkv");
    write_file(&disabled_movie, b"v");
    let error = service
        .scrape_path(&path_str(&disabled_movie), ScrapeOptions::default())
        .await
        .expect_err("disabled root rejected");
    assert!(matches!(error, ScrapeError::Forbidden(_)));

    let music = root_dir(&harness, "music");
    create_root(&library, "Music", LibraryRootKind::Music, &music, true).await;
    let music_file = music.join("Fight Club (1999).mkv");
    write_file(&music_file, b"v");
    let error = service
        .scrape_path(&path_str(&music_file), ScrapeOptions::default())
        .await
        .expect_err("music root rejected");
    assert!(matches!(error, ScrapeError::Forbidden(_)));

    let watch_source = root_dir(&harness, "watch-source");
    let watch_target = root_dir(&harness, "watch-target");
    let watch_movie = watch_target.join("Fight Club (1999).mkv");
    write_file(&watch_movie, b"v");
    harness
        .add_watch(
            "Watch",
            &watch_source,
            &watch_target,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    let report = service
        .scrape_path(&path_str(&watch_movie), ScrapeOptions::default())
        .await
        .expect("watch target allowed");
    assert_eq!(report.root_id, None);
    assert_eq!(report.target_path, "Fight Club (1999).mkv");
    assert_eq!(report.scraped, 1);
    assert!(watch_target.join("Fight Club (1999).nfo").is_file());
}

#[tokio::test]
async fn limit_truncates_and_invalid_options_are_rejected() {
    let (harness, _mock, library, service) = setup("scrape-limit").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    write_file(&root.join("Fight Club (1999).mkv"), b"a");
    write_file(&root.join("Fight Club 2 (2000).mkv"), b"b");
    write_file(&root.join("Fight Club 3 (2001).mkv"), b"c");

    let report = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                limit: 2,
                download_artwork: false,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("limited scrape");
    assert_eq!(report.total_scanned, 2);
    assert_eq!(report.items.len(), 2);
    assert!(report.truncated);
    assert_eq!(report.nfo_written_count, 2);

    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                limit: 0,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("zero limit rejected");
    assert!(matches!(error, ScrapeError::InvalidInput { .. }));
    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                limit: 501,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("limit over max rejected");
    assert!(matches!(error, ScrapeError::InvalidInput { .. }));
    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                media_type: Some(MediaType::Music),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("music media type rejected");
    assert!(matches!(error, ScrapeError::InvalidInput { .. }));
}
