//! 独立原地影视刮削服务集成测试：本地 mock TMDB / 图片服务 + 临时媒体库根目录。

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use omni_engine::{IdentifyRequest, ScrapeError, ScrapeOptions, ScrapeService, ScrapeStorageMode};
use omni_storage::{
    LibraryItemFilter, LibraryItemType, LibraryRepo, LibraryRoot, LibraryRootKind, NewLibraryItem,
    NewLibraryRoot, OverwriteMode, TransferMode,
};
use serde_json::{Value, json};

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

#[derive(Clone)]
struct Mock {
    base: String,
    poster_hits: Arc<AtomicUsize>,
    fanart_hits: Arc<AtomicUsize>,
    tmdb_hits: Arc<AtomicUsize>,
    detail_entered: Arc<AtomicUsize>,
    detail_gate: Option<Arc<tokio::sync::Semaphore>>,
    empty_detail: Arc<AtomicBool>,
    empty_search: Arc<AtomicBool>,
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
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    if mock.empty_search.load(Ordering::SeqCst) {
        return Json(json!({"page": 1, "total_pages": 1, "total_results": 0, "results": []}));
    }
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
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    if mock.empty_search.load(Ordering::SeqCst) {
        return Json(json!({"page": 1, "total_pages": 1, "total_results": 0, "results": []}));
    }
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
    if mock.empty_detail.load(Ordering::SeqCst) {
        let id = id.parse::<u64>().unwrap_or(0);
        return Json(json!({ "id": id })).into_response();
    }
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
        "555" => movie_json(
            555,
            "Locked Film",
            "Locked Film Original",
            "2020-01-01",
            &mock.base,
            Some(format!("{}/locked-poster.png", mock.base)),
            Some(format!("{}/locked-fanart.jpg", mock.base)),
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
        "778" => movie_json(
            778,
            "Polyglot Poster",
            "Polyglot Poster Original",
            "2020-01-01",
            &mock.base,
            Some(format!("{}/polyglot.jpg", mock.base)),
            backdrop,
        ),
        "779" => movie_json(
            779,
            "Truncated Poster",
            "Truncated Poster Original",
            "2020-01-01",
            &mock.base,
            Some(format!("{}/truncated.jpg", mock.base)),
            backdrop,
        ),
        "780" => movie_json(
            780,
            "Trailing Poster",
            "Trailing Poster Original",
            "2020-01-01",
            &mock.base,
            Some(format!("{}/trailing.png", mock.base)),
            backdrop,
        ),
        "781" => movie_json(
            781,
            "Truncated Png Poster",
            "Truncated Png Poster Original",
            "2020-01-01",
            &mock.base,
            Some(format!("{}/truncated.png", mock.base)),
            backdrop,
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(value).into_response()
}

async fn mock_tv(State(mock): State<Mock>, AxumPath(id): AxumPath<String>) -> Response {
    mock.tmdb_hits.fetch_add(1, Ordering::SeqCst);
    match id.as_str() {
        "1396" => Json(tv_json(1396, &mock.base)).into_response(),
        "550" => Json(json!({
            "id": 550,
            "name": "Locked Show",
            "original_name": "Locked Show Original",
            "first_air_date": "2020-01-01",
            "overview": "Locked show overview",
            "poster_path": format!("{}/locked-poster.png", mock.base),
            "backdrop_path": format!("{}/locked-fanart.jpg", mock.base),
            "vote_average": 7.5,
            "genres": [{"id": 18, "name": "Drama"}],
            "number_of_seasons": 1,
            "number_of_episodes": 1,
            "status": "Ended"
        }))
        .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn mock_locked_poster() -> Response {
    Bytes::from_static(PNG_BYTES).into_response()
}

async fn mock_locked_fanart() -> Response {
    Bytes::from_static(JPEG_BYTES).into_response()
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

async fn mock_polyglot() -> Response {
    Bytes::from_static(b"\xFF\xD8\xFF<html><script>alert(1)</script>").into_response()
}

async fn mock_truncated_jpeg() -> Response {
    Bytes::from_static(&JPEG_BYTES[..JPEG_BYTES.len() - 2]).into_response()
}

async fn mock_trailing_png() -> Response {
    let mut bytes = PNG_BYTES.to_vec();
    bytes.extend_from_slice(b"<html><script>alert(1)</script>");
    Bytes::from(bytes).into_response()
}

async fn mock_truncated_png() -> Response {
    Bytes::from_static(&PNG_BYTES[..PNG_BYTES.len() - 4]).into_response()
}

async fn spawn_mock() -> (SocketAddr, Mock) {
    spawn_mock_with_gate(false).await
}

async fn spawn_gated_mock() -> (SocketAddr, Mock) {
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
        empty_search: Arc::new(AtomicBool::new(false)),
    };
    let router = Router::new()
        .route("/search/movie", get(mock_search_movie))
        .route("/search/tv", get(mock_search_tv))
        .route("/movie/{id}", get(mock_movie))
        .route("/tv/{id}", get(mock_tv))
        .route("/poster.jpg", get(mock_poster))
        .route("/fanart.jpg", get(mock_fanart))
        .route("/locked-poster.png", get(mock_locked_poster))
        .route("/locked-fanart.jpg", get(mock_locked_fanart))
        .route("/html.jpg", get(mock_html))
        .route("/polyglot.jpg", get(mock_polyglot))
        .route("/truncated.jpg", get(mock_truncated_jpeg))
        .route("/trailing.png", get(mock_trailing_png))
        .route("/truncated.png", get(mock_truncated_png))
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
    setup_with_mock(label, spawn_mock().await).await
}

async fn setup_gated(label: &str) -> (HarnessHolder, Mock, LibraryRepo, ScrapeService) {
    setup_with_mock(label, spawn_gated_mock().await).await
}

async fn setup_with_mock(
    label: &str,
    (addr, mock): (SocketAddr, Mock),
) -> (HarnessHolder, Mock, LibraryRepo, ScrapeService) {
    let harness = Harness::new(label, scraper_config(addr)).await;
    let library = LibraryRepo::new(harness.db.pool().clone());
    let service = ScrapeService::new(
        library.clone(),
        harness.watch.clone(),
        harness.scraper.clone(),
        harness.http.clone(),
    )
    .with_private_artwork_for_tests()
    .with_managed_media_dir(harness.dir.path.join("media"));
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

fn sidecar_options() -> ScrapeOptions {
    ScrapeOptions {
        storage_mode: ScrapeStorageMode::Sidecar,
        ..ScrapeOptions::default()
    }
}

#[tokio::test]
async fn movie_scrape_writes_nfo_poster_and_fanart() {
    let (harness, mock, library, service) = setup("scrape-movie").await;
    let root = root_dir(&harness, "movies");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");

    let report = service
        .scrape_path(&path_str(&movie), sidecar_options())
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
async fn managed_movie_scrape_writes_db_and_managed_artwork_without_touching_source() {
    let (harness, mock, library, service) = setup("scrape-managed-movie").await;
    let root = root_dir(&harness, "movies");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");
    let before: Vec<String> = std::fs::read_dir(&root)
        .expect("source dir readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();

    // 默认 ScrapeOptions 即 managed：零污染源目录。
    let report = service
        .scrape_path(&path_str(&movie), ScrapeOptions::default())
        .await
        .expect("managed movie scrapes");
    assert!(!report.dry_run);
    assert_eq!(report.root_id, Some(root_record.id));
    assert_eq!(report.nfo_written_count, 0);
    assert_eq!(report.artwork_written_count, 2);
    assert!(!report.rescanned);
    let item_report = &report.items[0];
    assert_eq!(item_report.status, "scraped");
    assert_eq!(item_report.title.as_deref(), Some("Fight Club"));
    assert_eq!(item_report.tmdb_id, Some(550));
    assert!(!item_report.nfo_written);
    assert!(!item_report.tvshow_nfo_written);
    assert!(item_report.poster_written);
    assert!(item_report.fanart_written);
    assert!(item_report.metadata_written);
    assert!(item_report.error.is_none());

    let after: Vec<String> = std::fs::read_dir(&root)
        .expect("source dir readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(before, after, "managed mode must not write into source dir");
    assert!(!root.join("Fight Club (1999).nfo").exists());
    assert!(!root.join("poster.jpg").exists());
    assert!(!root.join("fanart.jpg").exists());

    let items = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_record.id]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("items");
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item.item_type, LibraryItemType::Movie);
    assert_eq!(item.title, "Fight Club");
    assert!(
        item.overview
            .as_deref()
            .is_some_and(|overview| overview.contains("overview with"))
    );
    assert_eq!(item.tmdb_id.as_deref(), Some("550"));
    assert!(item.metadata_locked);
    let managed_dir = harness.dir.path.join("media");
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
}

#[tokio::test]
async fn managed_tv_scrape_builds_virtual_tmdb_hierarchy_and_skips_second_run() {
    let (harness, _mock, library, service) = setup("scrape-managed-tv").await;
    let root = root_dir(&harness, "tv");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let show_dir = root.join("Breaking Bad (2008)");
    let episode = show_dir.join("Season 01/Breaking Bad S01E01.mkv");
    write_file(&episode, b"video-bytes");

    let report = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("managed tv scrapes");
    assert_eq!(report.nfo_written_count, 0);
    assert!(report.items.iter().all(|item| item.metadata_written));
    assert!(!show_dir.join("tvshow.nfo").exists());
    assert!(!show_dir.join("poster.jpg").exists());
    assert!(!show_dir.join("Season 01/Breaking Bad S01E01.nfo").exists());

    let items = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_record.id]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("items");
    let series = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Series)
        .expect("virtual series");
    assert_eq!(series.path, "virtual://series/tmdb/1396");
    assert_eq!(series.tmdb_id.as_deref(), Some("1396"));
    assert!(!series.metadata_locked);
    let season = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Season)
        .expect("virtual season");
    assert_eq!(season.path, "virtual://season/tmdb/1396/1");
    assert_eq!(season.parent_id, Some(series.id));
    let episode_item = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Episode)
        .expect("episode");
    assert_eq!(episode_item.parent_id, Some(season.id));
    assert_eq!(episode_item.tmdb_id.as_deref(), Some("1396"));
    assert_eq!(episode_item.season_number, Some(1));
    assert_eq!(episode_item.episode_number, Some(1));
    assert!(episode_item.metadata_locked);
    let managed_dir = harness.dir.path.join("media");
    for (item, file) in [(&series, "poster.jpg"), (&episode_item, "poster.jpg")] {
        let path = managed_dir
            .join("artwork")
            .join(item.id.to_string())
            .join(file);
        assert!(path.is_file(), "managed artwork missing: {path:?}");
    }

    // 第二次运行：已锁定且封面完整 → 跳过，不重复请求。
    let second = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("second managed scrape");
    assert_eq!(second.scraped, 0);
    assert_eq!(second.skipped, 1);
    assert_eq!(second.failed, 0);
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
        .scrape_path(&path_str(&root), sidecar_options())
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
        .scrape_path(&path_str(&root), sidecar_options())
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
                storage_mode: ScrapeStorageMode::Sidecar,
                dry_run: true,
                ..sidecar_options()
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
        .scrape_path(&path_str(&movie), sidecar_options())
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
                storage_mode: ScrapeStorageMode::Sidecar,
                overwrite_nfo: true,
                overwrite_artwork: true,
                ..sidecar_options()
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
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(603),
                ..sidecar_options()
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
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(603),
                media_type: Some(MediaType::Movie),
                ..sidecar_options()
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
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(0),
                ..sidecar_options()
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
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(1396),
                ..sidecar_options()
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
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(1396),
                ..sidecar_options()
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
        .scrape_path(&path_str(&link_video), sidecar_options())
        .await
        .expect_err("symlink video rejected");
    assert!(matches!(error, ScrapeError::Forbidden(_)));
    assert!(!outside_dir.join("Outside (1999).nfo").exists());
    assert!(!outside_dir.join("poster.jpg").exists());

    let linked_show = harness.root().join("outside-show");
    write_file(&linked_show.join("Season 01/Outside S01E01.mkv"), b"ep");
    symlink(&linked_show, root.join("Linked Show")).expect("symlink show");
    let scan = service
        .scrape_path(&path_str(&root), sidecar_options())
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
        .scrape_path(&path_str(&nfo_dir), sidecar_options())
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
        .scrape_path(&path_str(&poster_dir), sidecar_options())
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
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(777),
                media_type: Some(MediaType::Movie),
                ..sidecar_options()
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
            .scrape_path(&bad, sidecar_options())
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
        .scrape_path(&path_str(&outside), sidecar_options())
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
        .scrape_path(&path_str(&disabled_movie), sidecar_options())
        .await
        .expect_err("disabled root rejected");
    assert!(matches!(error, ScrapeError::Forbidden(_)));

    let music = root_dir(&harness, "music");
    create_root(&library, "Music", LibraryRootKind::Music, &music, true).await;
    let music_file = music.join("Fight Club (1999).mkv");
    write_file(&music_file, b"v");
    let error = service
        .scrape_path(&path_str(&music_file), sidecar_options())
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
        .scrape_path(&path_str(&watch_movie), sidecar_options())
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
                storage_mode: ScrapeStorageMode::Sidecar,
                limit: 2,
                download_artwork: false,
                ..sidecar_options()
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
                storage_mode: ScrapeStorageMode::Sidecar,
                limit: 0,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("zero limit rejected");
    assert!(matches!(error, ScrapeError::InvalidInput { .. }));
    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                limit: 501,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("limit over max rejected");
    assert!(matches!(error, ScrapeError::InvalidInput { .. }));
    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                media_type: Some(MediaType::Music),
                ..sidecar_options()
            },
        )
        .await
        .expect_err("music media type rejected");
    assert!(matches!(error, ScrapeError::InvalidInput { .. }));
}

#[tokio::test]
async fn concurrent_scrapes_are_capped_at_two_tasks() {
    let (harness, mock, library, service) = setup_gated("scrape-concurrency").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let mut paths = Vec::new();
    for index in 0..3 {
        let file = root.join(format!("Movie {index} (1999).mkv"));
        write_file(&file, b"v");
        paths.push(path_str(&file));
    }

    let first = {
        let service = service.clone();
        let path = paths[0].clone();
        tokio::spawn(async move {
            service
                .scrape_path(
                    &path,
                    ScrapeOptions {
                        storage_mode: ScrapeStorageMode::Sidecar,
                        tmdb_id: Some(550),
                        media_type: Some(MediaType::Movie),
                        download_artwork: false,
                        ..sidecar_options()
                    },
                )
                .await
        })
    };
    let second = {
        let service = service.clone();
        let path = paths[1].clone();
        tokio::spawn(async move {
            service
                .scrape_path(
                    &path,
                    ScrapeOptions {
                        storage_mode: ScrapeStorageMode::Sidecar,
                        tmdb_id: Some(603),
                        media_type: Some(MediaType::Movie),
                        download_artwork: false,
                        ..sidecar_options()
                    },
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
    .expect("two tasks enter TMDB detail");

    let busy = service
        .scrape_path(
            &paths[2],
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(550),
                media_type: Some(MediaType::Movie),
                download_artwork: false,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("third task rejected");
    assert!(matches!(busy, ScrapeError::Busy), "unexpected: {busy:?}");

    mock.detail_gate
        .as_ref()
        .expect("gated mock has a gate")
        .add_permits(2);
    first
        .await
        .expect("first joins")
        .expect("first task succeeds");
    second
        .await
        .expect("second joins")
        .expect("second task succeeds");
    assert_eq!(mock.detail_entered.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn complete_outputs_skip_without_network_and_missing_poster_still_fetches() {
    let (harness, mock, library, service) = setup("scrape-skip-complete").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"v");
    let nfo = root.join("Fight Club (1999).nfo");
    write_file(&nfo, b"OLD-NFO");
    write_file(&root.join("poster.jpg"), JPEG_BYTES);
    write_file(&root.join("fanart.jpg"), PNG_BYTES);

    let report = service
        .scrape_path(&path_str(&movie), sidecar_options())
        .await
        .expect("complete entry skips");
    assert_eq!(report.total_scanned, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.scraped, 0);
    assert_eq!(report.nfo_written_count, 0);
    assert_eq!(report.artwork_written_count, 0);
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&nfo).expect("old nfo"), b"OLD-NFO");

    std::fs::remove_file(root.join("poster.jpg")).expect("poster removed");
    let report = service
        .scrape_path(&path_str(&movie), sidecar_options())
        .await
        .expect("missing poster triggers fetch");
    assert_eq!(report.scraped, 1);
    assert_eq!(report.nfo_written_count, 0);
    assert_eq!(report.artwork_written_count, 1);
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 0);
    let item = &report.items[0];
    assert_eq!(item.status, "scraped");
    assert!(!item.nfo_written);
    assert!(item.poster_written);
    assert!(!item.fanart_written);
    assert_eq!(std::fs::read(&nfo).expect("old nfo untouched"), b"OLD-NFO");
    assert_eq!(
        std::fs::read(root.join("fanart.jpg")).expect("old fanart untouched"),
        PNG_BYTES
    );
    assert_eq!(
        std::fs::read(root.join("poster.jpg")).expect("poster written"),
        JPEG_BYTES
    );
}

#[tokio::test]
async fn same_directory_movies_deduplicate_artwork_and_count_unique_files() {
    let (harness, mock, library, service) = setup("scrape-artwork-dedup").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    write_file(&root.join("Fight Club (1999).mkv"), b"a");
    write_file(&root.join("Matrix (1999).mkv"), b"b");

    let report = service
        .scrape_path(&path_str(&root), sidecar_options())
        .await
        .expect("scrapes same directory");
    assert_eq!(report.total_scanned, 2);
    assert_eq!(report.scraped, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(report.nfo_written_count, 2);
    assert_eq!(report.artwork_written_count, 2);
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        report
            .items
            .iter()
            .filter(|item| item.poster_written)
            .count(),
        1
    );
    assert_eq!(
        report
            .items
            .iter()
            .filter(|item| item.fanart_written)
            .count(),
        1
    );
    assert_eq!(
        std::fs::read(root.join("poster.jpg")).expect("poster written"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(root.join("fanart.jpg")).expect("fanart written"),
        PNG_BYTES
    );
}

#[tokio::test]
async fn tv_files_directly_in_root_skip_show_level_outputs_and_are_independent_units() {
    let (harness, _mock, library, service) = setup("scrape-tv-direct-root").await;
    let root = root_dir(&harness, "tv-direct");
    create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    write_file(&root.join("Show A S01E01.mkv"), b"a");
    write_file(&root.join("Show B S01E01.mkv"), b"b");

    let report = service
        .scrape_path(&path_str(&root), sidecar_options())
        .await
        .expect("direct episodes scrape");
    assert_eq!(report.total_scanned, 2);
    assert_eq!(report.scraped, 2);
    assert_eq!(report.nfo_written_count, 2);
    assert_eq!(report.artwork_written_count, 0);
    assert!(!root.join("tvshow.nfo").exists());
    assert!(!root.join("poster.jpg").exists());
    assert!(!root.join("fanart.jpg").exists());
    assert!(root.join("Show A S01E01.nfo").is_file());
    assert!(root.join("Show B S01E01.nfo").is_file());
    assert!(
        report
            .items
            .iter()
            .all(|item| !item.tvshow_nfo_written && !item.poster_written && !item.fanart_written)
    );

    let scope_root = root_dir(&harness, "tv-direct-scope");
    create_root(
        &library,
        "TV Scope",
        LibraryRootKind::TvShows,
        &scope_root,
        true,
    )
    .await;
    write_file(&scope_root.join("Show A S01E01.mkv"), b"a");
    write_file(&scope_root.join("Show B S01E01.mkv"), b"b");
    let error = service
        .scrape_path(
            &path_str(&scope_root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(1396),
                limit: 1,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("multiple direct episodes rejected");
    match error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!scope_root.join("tvshow.nfo").exists());
    assert!(!scope_root.join("poster.jpg").exists());
    assert!(!scope_root.join("fanart.jpg").exists());
    assert!(!scope_root.join("Show A S01E01.nfo").exists());
    assert!(!scope_root.join("Show B S01E01.nfo").exists());

    let single_root = root_dir(&harness, "tv-direct-single");
    create_root(
        &library,
        "TV Single",
        LibraryRootKind::TvShows,
        &single_root,
        true,
    )
    .await;
    write_file(&single_root.join("Show C S01E01.mkv"), b"c");
    let single = service
        .scrape_path(
            &path_str(&single_root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(1396),
                ..sidecar_options()
            },
        )
        .await
        .expect("single direct episode succeeds");
    assert_eq!(single.scraped, 1);
    assert_eq!(single.nfo_written_count, 1);
    assert_eq!(single.artwork_written_count, 0);
    assert!(!single_root.join("tvshow.nfo").exists());
    assert!(!single_root.join("poster.jpg").exists());
    assert!(!single_root.join("fanart.jpg").exists());
    assert!(single_root.join("Show C S01E01.nfo").is_file());
}

#[tokio::test]
async fn tmdb_id_scope_is_validated_before_limit_and_writes() {
    let (harness, mock, library, service) = setup("scrape-tmdb-limit").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    write_file(&root.join("Movie A (1999).mkv"), b"a");
    write_file(&root.join("Movie B (2000).mkv"), b"b");

    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(550),
                limit: 1,
                download_artwork: false,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("two movies rejected before limit");
    match error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!root.join("Movie A (1999).nfo").exists());
    assert!(!root.join("Movie B (2000).nfo").exists());
    assert!(!root.join("poster.jpg").exists());
    assert!(!root.join("fanart.jpg").exists());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 0);

    let tv_root = root_dir(&harness, "tv-limit");
    create_root(&library, "TV", LibraryRootKind::TvShows, &tv_root, true).await;
    write_file(&tv_root.join("Show A/Season 01/Show A S01E01.mkv"), b"a");
    write_file(&tv_root.join("Show B/Season 01/Show B S01E01.mkv"), b"b");
    let error = service
        .scrape_path(
            &path_str(&tv_root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(1396),
                limit: 1,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("two shows rejected before limit");
    match error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!tv_root.join("Show A/tvshow.nfo").exists());
    assert!(!tv_root.join("Show B/tvshow.nfo").exists());
    assert!(!tv_root.join("Show A/Season 01/Show A S01E01.nfo").exists());
    assert!(!tv_root.join("Show B/Season 01/Show B S01E01.nfo").exists());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mixed_directory_limit_skips_complete_entries_without_starvation() {
    let (harness, mock, library, service) = setup("scrape-mixed-limit").await;
    let root = root_dir(&harness, "movies-mixed");
    create_root(
        &library,
        "Movies Mixed",
        LibraryRootKind::Movies,
        &root,
        true,
    )
    .await;
    for name in ["Complete A (1999)", "Complete B (2000)"] {
        let dir = root.join(name);
        write_file(&dir.join(format!("{name}.mkv")), b"v");
        write_file(&dir.join(format!("{name}.nfo")), b"EXISTING");
        write_file(&dir.join("poster.jpg"), JPEG_BYTES);
        write_file(&dir.join("fanart.jpg"), PNG_BYTES);
    }
    let pending_dir = root.join("Pending C (2001)");
    write_file(&pending_dir.join("Pending C (2001).mkv"), b"v");

    let report = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                limit: 1,
                ..sidecar_options()
            },
        )
        .await
        .expect("mixed directory scrapes");
    assert_eq!(report.total_scanned, 3);
    assert_eq!(report.skipped, 2);
    assert_eq!(report.scraped, 1);
    assert_eq!(report.failed, 0);
    assert!(!report.truncated);
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 1);
    assert!(pending_dir.join("Pending C (2001).nfo").is_file());
    assert!(pending_dir.join("poster.jpg").is_file());
    assert!(pending_dir.join("fanart.jpg").is_file());
    assert_eq!(
        std::fs::read(root.join("Complete A (1999)/Complete A (1999).nfo")).expect("old nfo"),
        b"EXISTING"
    );

    let truncated_root = root_dir(&harness, "movies-mixed-truncated");
    create_root(
        &library,
        "Movies Mixed Truncated",
        LibraryRootKind::Movies,
        &truncated_root,
        true,
    )
    .await;
    for name in ["Complete A (1999)", "Complete B (2000)"] {
        let dir = truncated_root.join(name);
        write_file(&dir.join(format!("{name}.mkv")), b"v");
        write_file(&dir.join(format!("{name}.nfo")), b"EXISTING");
        write_file(&dir.join("poster.jpg"), JPEG_BYTES);
        write_file(&dir.join("fanart.jpg"), PNG_BYTES);
    }
    let pending_c = truncated_root.join("Pending C (2001)");
    let pending_d = truncated_root.join("Pending D (2002)");
    write_file(&pending_c.join("Pending C (2001).mkv"), b"v");
    write_file(&pending_d.join("Pending D (2002).mkv"), b"v");
    let report = service
        .scrape_path(
            &path_str(&truncated_root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                limit: 1,
                ..sidecar_options()
            },
        )
        .await
        .expect("mixed directory with extra pending scrapes");
    assert_eq!(report.total_scanned, 3);
    assert_eq!(report.skipped, 2);
    assert_eq!(report.scraped, 1);
    assert!(report.truncated);
    assert!(pending_c.join("Pending C (2001).nfo").is_file());
    assert!(!pending_d.join("Pending D (2002).nfo").exists());
}

#[tokio::test]
async fn polyglot_truncated_and_trailing_artwork_are_rejected_without_writing() {
    let (harness, _mock, library, service) = setup("scrape-image-containers").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    for (id, dir_name) in [
        (778, "Polyglot (2020)"),
        (779, "Truncated (2020)"),
        (780, "Trailing (2020)"),
        (781, "Truncated Png (2020)"),
    ] {
        let dir = root.join(dir_name);
        let movie = dir.join(format!("{dir_name}.mkv"));
        write_file(&movie, b"v");
        let report = service
            .scrape_path(
                &path_str(&movie),
                ScrapeOptions {
                    storage_mode: ScrapeStorageMode::Sidecar,
                    tmdb_id: Some(id),
                    media_type: Some(MediaType::Movie),
                    ..sidecar_options()
                },
            )
            .await
            .expect("reports artwork failure");
        assert_eq!(report.failed, 1, "{dir_name}");
        let item = &report.items[0];
        assert_eq!(item.status, "failed");
        assert!(!item.poster_written);
        assert!(
            item.error.as_deref().unwrap_or_default().contains("图片"),
            "{dir_name}: {:?}",
            item.error
        );
        assert!(!dir.join("poster.jpg").exists(), "{dir_name}");
    }
}

#[tokio::test]
async fn tmdb_id_rejects_truncated_traversal_hard_cap() {
    let (harness, mock, library, service) = setup("scrape-hard-cap").await;
    let root = root_dir(&harness, "movies-hard-cap");
    create_root(
        &library,
        "Movies Hard Cap",
        LibraryRootKind::Movies,
        &root,
        true,
    )
    .await;
    for index in 0..=omni_engine::MAX_SCRAPE_SCAN_FILES {
        write_file(&root.join(format!("File {index:05}.mkv")), b"v");
    }

    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(550),
                download_artwork: false,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("hard cap traversal rejected with tmdb_id");
    match error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 0);
    assert!(!root.join("File 00000.nfo").exists());
    assert!(!root.join("poster.jpg").exists());
}

#[tokio::test]
async fn overwrite_nfo_alone_forces_rewrite_when_artwork_is_complete() {
    let (harness, mock, library, service) = setup("scrape-overwrite-nfo").await;
    let root = root_dir(&harness, "movies-overwrite-nfo");
    create_root(
        &library,
        "Movies Overwrite NFO",
        LibraryRootKind::Movies,
        &root,
        true,
    )
    .await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"v");
    let nfo = root.join("Fight Club (1999).nfo");
    write_file(&nfo, b"OLD-NFO");
    write_file(&root.join("poster.jpg"), JPEG_BYTES);
    write_file(&root.join("fanart.jpg"), PNG_BYTES);

    let report = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                overwrite_nfo: true,
                download_artwork: false,
                ..sidecar_options()
            },
        )
        .await
        .expect("overwrite_nfo forces scrape");
    assert_eq!(report.scraped, 1);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.nfo_written_count, 1);
    assert_eq!(report.artwork_written_count, 0);
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
    assert!(report.items[0].nfo_written);
    let content = std::fs::read_to_string(&nfo).expect("nfo reads");
    assert_ne!(content, "OLD-NFO");
    assert!(content.contains("Fight Club"));
    assert_eq!(
        std::fs::read(root.join("poster.jpg")).expect("poster untouched"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(root.join("fanart.jpg")).expect("fanart untouched"),
        PNG_BYTES
    );
}

#[tokio::test]
async fn tmdb_id_scope_rejects_files_beyond_depth_limit() {
    let (harness, mock, library, service) = setup("scrape-depth-cap").await;
    let root = root_dir(&harness, "movies-depth");
    create_root(
        &library,
        "Movies Depth",
        LibraryRootKind::Movies,
        &root,
        true,
    )
    .await;
    write_file(&root.join("Top (1999).mkv"), b"a");
    let mut deep = root.clone();
    for index in 0..17 {
        deep = deep.join(format!("Level {index:02}"));
    }
    write_file(&deep.join("Deep (2000).mkv"), b"b");

    let error = service
        .scrape_path(
            &path_str(&root),
            ScrapeOptions {
                storage_mode: ScrapeStorageMode::Sidecar,
                tmdb_id: Some(550),
                limit: 1,
                download_artwork: false,
                ..sidecar_options()
            },
        )
        .await
        .expect_err("depth truncation rejected with tmdb_id");
    match error {
        ScrapeError::InvalidInput { field, .. } => assert_eq!(field, "tmdb_id"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 0);
    assert!(!root.join("Top (1999).nfo").exists());
    assert!(!root.join("poster.jpg").exists());
}

async fn root_items(library: &LibraryRepo, root_id: i64) -> Vec<omni_storage::LibraryItem> {
    library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            ..LibraryItemFilter::default()
        })
        .await
        .expect("items")
}

#[tokio::test]
async fn locked_episode_default_scrape_preserves_hierarchy_and_uses_locked_tmdb_artwork() {
    let (harness, mock, library, service) = setup("scrape-locked-episode").await;
    let root = root_dir(&harness, "tv-locked");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let show_dir = root.join("Wrong Show (2020)");
    let episode_path = show_dir.join("Season 02/Wrong Show S02E03.mkv");
    write_file(&episode_path, b"video-bytes");

    // 手工识别结果：tmdb 550、Season 7 / Episode 5、锁定；文件名会被识别成另一部剧（1396）。
    let mut series = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Series,
        "Locked Show",
        "virtual://series/tmdb/550",
    );
    series.tmdb_id = Some("550".to_owned());
    series.metadata_locked = true;
    let series = library.upsert_item(&series).await.expect("series inserts");
    let mut season = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Season,
        "Season 7",
        "virtual://season/tmdb/550/7",
    );
    season.parent_id = Some(series.id);
    season.season_number = Some(7);
    season.tmdb_id = Some("550".to_owned());
    season.metadata_locked = true;
    let season = library.upsert_item(&season).await.expect("season inserts");
    let canonical = std::fs::canonicalize(&episode_path).expect("episode canonicalizes");
    let mut episode = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Episode,
        "Locked Episode",
        canonical.to_string_lossy().into_owned(),
    );
    episode.parent_id = Some(season.id);
    episode.season_number = Some(7);
    episode.episode_number = Some(5);
    episode.tmdb_id = Some("550".to_owned());
    episode.metadata_locked = true;
    let episode = library
        .upsert_item(&episode)
        .await
        .expect("episode inserts");

    let report = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("locked episode scrapes");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    assert_eq!(report.items.len(), 1);
    assert!(report.items[0].metadata_written);

    let after = library
        .get_item(episode.id)
        .await
        .expect("get episode")
        .expect("episode exists");
    assert_eq!(
        after.parent_id,
        Some(season.id),
        "must not reparent locked episode"
    );
    assert_eq!(after.season_number, Some(7));
    assert_eq!(after.episode_number, Some(5));
    assert_eq!(after.title, "Locked Episode");
    assert_eq!(after.tmdb_id.as_deref(), Some("550"));
    assert!(after.metadata_locked);

    // 文件名识别出的 1396 不得建立虚拟层级或写入封面。
    assert!(
        library
            .find_item_by_path(root_record.id, "virtual://series/tmdb/1396")
            .await
            .expect("query")
            .is_none()
    );
    assert!(
        library
            .find_item_by_path(root_record.id, "virtual://season/tmdb/1396/2")
            .await
            .expect("query")
            .is_none()
    );

    // 缺失封面只能来自锁定条目自己的 tmdb_id=550（PNG 海报 / JPEG 背景），不是 1396 的图。
    let managed = harness.dir.path.join("media");
    let artwork = |id: i64, name: &str| managed.join("artwork").join(id.to_string()).join(name);
    assert_eq!(
        std::fs::read(artwork(episode.id, "poster.jpg")).expect("locked episode poster"),
        PNG_BYTES
    );
    assert_eq!(
        std::fs::read(artwork(episode.id, "fanart.jpg")).expect("locked episode fanart"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(artwork(series.id, "poster.jpg")).expect("locked series poster"),
        PNG_BYTES
    );
    assert_eq!(
        std::fs::read(artwork(series.id, "fanart.jpg")).expect("locked series fanart"),
        JPEG_BYTES
    );
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn locked_series_missing_one_variant_does_not_overwrite_existing_poster() {
    let (harness, mock, library, service) = setup("scrape-locked-series-art").await;
    let root = root_dir(&harness, "tv-locked-series");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let show_dir = root.join("Breaking Bad (2008)");
    let episode1 = show_dir.join("Season 01/Breaking Bad S01E01.mkv");
    write_file(&episode1, b"ep1");

    service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("initial scrape");
    let items = root_items(&library, root_record.id).await;
    let episode_item = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Episode)
        .expect("episode");
    let series = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Series)
        .expect("series");
    let season = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Season)
        .expect("season");

    // 通过显式 identify(lock=true) 锁定整个虚拟层级。
    service
        .identify_item(
            episode_item.id,
            IdentifyRequest {
                media_type: MediaType::Tv,
                tmdb_id: 1396,
                season_number: Some(1),
                episode_number: Some(1),
                download_artwork: false,
                lock: true,
            },
        )
        .await
        .expect("identify locks hierarchy");
    assert!(
        library
            .get_item(series.id)
            .await
            .expect("get")
            .expect("series")
            .metadata_locked
    );
    assert!(
        library
            .get_item(season.id)
            .await
            .expect("get")
            .expect("season")
            .metadata_locked
    );

    // 锁定 Series 保留用户定制海报（PNG），只缺背景图。
    let managed = harness.dir.path.join("media");
    let series_artwork = |name: &str| {
        managed
            .join("artwork")
            .join(series.id.to_string())
            .join(name)
    };
    std::fs::write(series_artwork("poster.jpg"), PNG_BYTES).expect("custom poster");
    std::fs::remove_file(series_artwork("fanart.jpg")).expect("remove fanart");
    let poster_hits = mock.poster_hits.load(Ordering::SeqCst);
    let fanart_hits = mock.fanart_hits.load(Ordering::SeqCst);

    // 新增一集（未锁定），自动刮削会走 ensure_virtual_tv_hierarchy 并复用已锁定 Series。
    let episode2 = show_dir.join("Season 01/Breaking Bad S01E02.mkv");
    write_file(&episode2, b"ep2");
    let report = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("second scrape");
    assert_eq!(report.failed, 0, "{:?}", report.items);

    assert_eq!(
        std::fs::read(series_artwork("poster.jpg")).expect("series poster"),
        PNG_BYTES,
        "existing custom series poster must not be overwritten"
    );
    assert_eq!(
        std::fs::read(series_artwork("fanart.jpg")).expect("series fanart"),
        PNG_BYTES,
        "missing series fanart is downloaded from TMDB"
    );
    assert_eq!(
        mock.poster_hits.load(Ordering::SeqCst),
        poster_hits,
        "existing poster variant must not be downloaded again"
    );
    assert_eq!(
        mock.fanart_hits.load(Ordering::SeqCst),
        fanart_hits + 1,
        "only the missing fanart variant is downloaded"
    );
    let series_after = library
        .get_item(series.id)
        .await
        .expect("get")
        .expect("series");
    assert!(series_after.metadata_locked);
    assert_eq!(
        series_after.poster_path.as_deref(),
        Some(series_artwork("poster.jpg").to_string_lossy().as_ref())
    );

    let episode2_path = std::fs::canonicalize(&episode2)
        .expect("episode2 canonicalizes")
        .to_string_lossy()
        .into_owned();
    let episode2_item = library
        .find_item_by_path(root_record.id, &episode2_path)
        .await
        .expect("query")
        .expect("episode2 exists");
    assert_eq!(
        std::fs::read(
            managed
                .join("artwork")
                .join(episode2_item.id.to_string())
                .join("poster.jpg")
        )
        .expect("episode2 poster"),
        PNG_BYTES
    );
}

#[tokio::test]
async fn identify_lock_false_is_applied_to_virtual_series_and_season() {
    let (harness, _mock, library, service) = setup("identify-lock-passthrough").await;
    let root = root_dir(&harness, "tv-identify-lock");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let show_dir = root.join("Breaking Bad (2008)");
    let episode_path = show_dir.join("Season 01/Breaking Bad S01E01.mkv");
    write_file(&episode_path, b"ep1");

    service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("initial scrape");
    let items = root_items(&library, root_record.id).await;
    let episode = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Episode)
        .expect("episode");
    let series_id = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Series)
        .expect("series")
        .id;
    let season_id = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Season)
        .expect("season")
        .id;

    for lock in [true, false] {
        let updated = service
            .identify_item(
                episode.id,
                IdentifyRequest {
                    media_type: MediaType::Tv,
                    tmdb_id: 1396,
                    season_number: Some(1),
                    episode_number: Some(1),
                    download_artwork: false,
                    lock,
                },
            )
            .await
            .expect("identify");
        assert_eq!(updated.metadata_locked, lock);
        let season = library
            .get_item(season_id)
            .await
            .expect("get")
            .expect("season");
        let series = library
            .get_item(series_id)
            .await
            .expect("get")
            .expect("series");
        assert_eq!(
            season.metadata_locked, lock,
            "season lock must follow request"
        );
        assert_eq!(
            series.metadata_locked, lock,
            "series lock must follow request"
        );
    }
}

#[tokio::test]
async fn locked_movie_default_scrape_uses_existing_tmdb_and_drops_local_poster_path() {
    let (harness, mock, library, service) = setup("scrape-locked-movie").await;
    let root = root_dir(&harness, "movies-locked");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("The Matrix (1999).mkv");
    write_file(&movie, b"video-bytes");
    let local_poster = root.join("poster.jpg");
    write_file(&local_poster, JPEG_BYTES);

    let canonical = std::fs::canonicalize(&movie).expect("movie canonicalizes");
    let mut draft = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Movie,
        "Locked Film",
        canonical.to_string_lossy().into_owned(),
    );
    draft.tmdb_id = Some("555".to_owned());
    draft.metadata_locked = true;
    draft.poster_path = Some(local_poster.to_string_lossy().into_owned());
    let movie_item = library.upsert_item(&draft).await.expect("movie inserts");
    assert!(movie_item.metadata_locked);
    let stored = library
        .find_item_by_path(root_record.id, &movie_item.path)
        .await
        .expect("query")
        .expect("stored movie");
    assert_eq!(stored.id, movie_item.id);
    assert!(stored.metadata_locked);

    let report = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("locked movie scrapes");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    assert_eq!(report.items.len(), 1);

    let after = library
        .get_item(movie_item.id)
        .await
        .expect("get")
        .expect("movie exists");
    assert_eq!(after.title, "Locked Film");
    assert_eq!(after.tmdb_id.as_deref(), Some("555"));
    assert!(after.metadata_locked);
    let managed = harness.dir.path.join("media");
    let expected_poster = managed
        .join("artwork")
        .join(movie_item.id.to_string())
        .join("poster.jpg");
    assert_eq!(
        after.poster_path.as_deref(),
        Some(expected_poster.to_string_lossy().as_ref()),
        "source-directory poster path must not be frozen into managed metadata"
    );
    assert_eq!(
        std::fs::read(&expected_poster).expect("managed poster"),
        PNG_BYTES,
        "artwork must come from the locked tmdb_id=555, not filename-recognized 550"
    );
    assert_eq!(
        std::fs::read(
            managed
                .join("artwork")
                .join(movie_item.id.to_string())
                .join("fanart.jpg")
        )
        .expect("managed fanart"),
        JPEG_BYTES
    );
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.poster_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock.fanart_hits.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn episode_artwork_fallback_does_not_follow_symlinked_series_poster() {
    let (harness, _mock, library, service) = setup("scrape-series-symlink-art").await;
    let root = root_dir(&harness, "tv-series-symlink");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let show_dir = root.join("Breaking Bad (2008)");
    write_file(&show_dir.join("Season 01/Breaking Bad S01E01.mkv"), b"ep1");
    service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("initial scrape");
    let items = root_items(&library, root_record.id).await;
    let episode = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Episode)
        .expect("episode");
    let series = items
        .iter()
        .find(|item| item.item_type == LibraryItemType::Series)
        .expect("series");
    service
        .identify_item(
            episode.id,
            IdentifyRequest {
                media_type: MediaType::Tv,
                tmdb_id: 1396,
                season_number: Some(1),
                episode_number: Some(1),
                download_artwork: false,
                lock: true,
            },
        )
        .await
        .expect("identify locks hierarchy");

    let managed = harness.dir.path.join("media");
    let series_poster = managed
        .join("artwork")
        .join(series.id.to_string())
        .join("poster.jpg");
    std::fs::remove_file(&series_poster).expect("remove managed poster");
    let external = harness.dir.path.join("external-poster.png");
    std::fs::write(&external, PNG_BYTES).expect("external image writes");
    std::os::unix::fs::symlink(&external, &series_poster).expect("symlink creates");

    let episode2 = show_dir.join("Season 01/Breaking Bad S01E02.mkv");
    write_file(&episode2, b"ep2");
    let report = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("second scrape");
    assert_eq!(report.failed, 0, "{:?}", report.items);

    let episode2_path = std::fs::canonicalize(&episode2)
        .expect("episode2 canonicalizes")
        .to_string_lossy()
        .into_owned();
    let episode2_item = library
        .find_item_by_path(root_record.id, &episode2_path)
        .await
        .expect("query")
        .expect("episode2 exists");
    let episode2_dir = managed.join("artwork").join(episode2_item.id.to_string());
    assert!(
        !episode2_dir.join("poster.jpg").exists(),
        "symlinked series poster must not be copied into episode artwork"
    );
    assert!(episode2_item.poster_path.is_none());
    assert!(
        episode2_dir.join("fanart.jpg").is_file(),
        "valid managed fanart is still used as episode fallback"
    );
}

#[tokio::test]
async fn locked_movie_without_artwork_download_preserves_existing_local_poster_path() {
    let (harness, _mock, library, service) = setup("scrape-locked-no-artwork").await;
    let root = root_dir(&harness, "movies-locked-no-artwork");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("The Matrix (1999).mkv");
    write_file(&movie, b"video-bytes");
    let local_poster = root.join("poster.jpg");
    write_file(&local_poster, JPEG_BYTES);
    let local_poster_path = std::fs::canonicalize(&local_poster)
        .expect("poster canonicalizes")
        .to_string_lossy()
        .into_owned();
    let canonical = std::fs::canonicalize(&movie).expect("movie canonicalizes");
    let mut draft = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Movie,
        "Locked Film",
        canonical.to_string_lossy().into_owned(),
    );
    draft.tmdb_id = Some("555".to_owned());
    draft.metadata_locked = true;
    draft.poster_path = Some(local_poster_path.clone());
    let movie_item = library.upsert_item(&draft).await.expect("movie inserts");

    let report = service
        .scrape_library_root(
            root_record.id,
            ScrapeOptions {
                download_artwork: false,
                ..ScrapeOptions::default()
            },
            false,
        )
        .await
        .expect("locked movie scrape without artwork download");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    let after = library
        .get_item(movie_item.id)
        .await
        .expect("get")
        .expect("movie exists");
    assert_eq!(
        after.poster_path.as_deref(),
        Some(local_poster_path.as_str()),
        "download_artwork=false must not clear an existing local poster path"
    );

    service
        .identify_item(
            movie_item.id,
            IdentifyRequest {
                media_type: MediaType::Movie,
                tmdb_id: 555,
                season_number: None,
                episode_number: None,
                download_artwork: false,
                lock: true,
            },
        )
        .await
        .expect("identify without artwork download");
    let identified = library
        .get_item(movie_item.id)
        .await
        .expect("get")
        .expect("movie exists");
    assert_eq!(
        identified.poster_path.as_deref(),
        Some(local_poster_path.as_str()),
        "identify(download_artwork=false) must preserve an existing local poster path"
    );
    assert!(identified.metadata_locked);
}

#[tokio::test]
async fn managed_tv_scrape_then_scan_preserves_tmdb_virtual_series_title() {
    let (harness, _mock, library, service) = setup("scrape-scan-title").await;
    let root = root_dir(&harness, "tv-scan-title");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let show_dir = root.join("Download Pack Dir");
    let episode = show_dir.join("Wrong Show S01E01.mkv");
    write_file(&episode, b"video-bytes");

    let report = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("managed tv scrapes");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    let series_before = library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root_record.id]),
            item_types: vec![LibraryItemType::Series],
            ..LibraryItemFilter::default()
        })
        .await
        .expect("series query")
        .into_iter()
        .next()
        .expect("virtual series");
    assert_eq!(series_before.title, "Breaking Bad");
    assert!(!series_before.metadata_locked);

    let stats = omni_emby::scan_library_root(&library, &root_record)
        .await
        .expect("rescan after scrape");
    assert_eq!(stats.file_errors, 0);
    let series_after = library
        .get_item(series_before.id)
        .await
        .expect("get series")
        .expect("series exists");
    assert_eq!(
        series_after.title, "Breaking Bad",
        "scanner must not replace TMDB virtual series title with episode filename"
    );
    assert!(!series_after.metadata_locked);

    let second = service
        .scrape_library_root(root_record.id, ScrapeOptions::default(), false)
        .await
        .expect("second managed scrape");
    assert_eq!(second.scraped, 0);
    assert_eq!(second.skipped, 1);
    assert_eq!(second.failed, 0);
}

#[tokio::test]
async fn managed_show_dry_run_reports_locked_and_unlocked_episodes_together() {
    let (harness, _mock, library, service) = setup("scrape-show-mixed-dryrun").await;
    let root = root_dir(&harness, "tv-mixed-dryrun");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let season = root.join("Show/Season 01");
    let locked_episode = season.join("Show S01E01.mkv");
    let unlocked_episode = season.join("Show S01E02.mkv");
    write_file(&locked_episode, b"episode one");
    write_file(&unlocked_episode, b"episode two");
    let canonical = std::fs::canonicalize(&locked_episode).expect("episode canonicalizes");
    let mut draft = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Episode,
        "Locked Episode",
        canonical.to_string_lossy().into_owned(),
    );
    draft.tmdb_id = Some("1396".to_owned());
    draft.season_number = Some(1);
    draft.episode_number = Some(1);
    draft.metadata_locked = true;
    library
        .upsert_item(&draft)
        .await
        .expect("locked episode seed");

    let report = service
        .scrape_library_root(
            root_record.id,
            ScrapeOptions {
                dry_run: true,
                ..ScrapeOptions::default()
            },
            false,
        )
        .await
        .expect("dry-run managed show scrape");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    assert_eq!(
        report.items.len(),
        2,
        "locked pre-report and unlocked preview must both be returned"
    );
    assert!(
        report
            .items
            .iter()
            .any(|item| item.title.as_deref() == Some("Locked Episode"))
    );
    assert!(report.items.iter().all(|item| item.status == "preview"));
}

#[tokio::test]
async fn identify_tv_inherits_existing_season_and_episode_when_omitted() {
    let (harness, _mock, library, service) = setup("identify-inherit").await;
    let root = root_dir(&harness, "tv-identify-inherit");
    let root_record = create_root(&library, "TV", LibraryRootKind::TvShows, &root, true).await;
    let episode_path = root.join("Show/Season 01/Show S01E01.mkv");
    write_file(&episode_path, b"episode bytes");
    let canonical = std::fs::canonicalize(&episode_path).expect("episode canonicalizes");
    let mut draft = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Episode,
        "Existing Episode",
        canonical.to_string_lossy().into_owned(),
    );
    draft.season_number = Some(1);
    draft.episode_number = Some(1);
    let item = library.upsert_item(&draft).await.expect("episode seed");

    let identified = service
        .identify_item(
            item.id,
            IdentifyRequest {
                media_type: MediaType::Tv,
                tmdb_id: 1396,
                season_number: None,
                episode_number: None,
                download_artwork: false,
                lock: false,
            },
        )
        .await
        .expect("identify inherits existing season/episode");
    assert_eq!(identified.season_number, Some(1));
    assert_eq!(identified.episode_number, Some(1));
    assert!(!identified.metadata_locked);
}

#[tokio::test]
async fn identify_item_clears_empty_detail_cache() {
    let (harness, mock, library, service) = setup("identify-empty-cache").await;
    let root = root_dir(&harness, "movies-identify-empty");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");
    let canonical = std::fs::canonicalize(&movie).expect("movie canonicalizes");
    let draft = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Movie,
        "Fight Club (1999)",
        canonical.to_string_lossy().into_owned(),
    );
    let item = library.upsert_item(&draft).await.expect("movie inserts");

    mock.empty_detail.store(true, Ordering::SeqCst);
    let empty = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("empty detail");
    assert!(empty.title.trim().is_empty());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    mock.empty_detail.store(false, Ordering::SeqCst);
    let updated = service
        .identify_item(
            item.id,
            IdentifyRequest {
                media_type: MediaType::Movie,
                tmdb_id: 550,
                season_number: None,
                episode_number: None,
                download_artwork: false,
                lock: true,
            },
        )
        .await
        .expect("identify");
    assert_eq!(updated.title, "Fight Club");
    assert_eq!(
        mock.tmdb_hits.load(Ordering::SeqCst),
        2,
        "manual identify must clear empty L1 and refetch detail"
    );
}

#[tokio::test]
async fn identify_item_validation_failure_keeps_cached_empty_detail() {
    let (harness, mock, library, service) = setup("identify-invalid-cache").await;
    let root = root_dir(&harness, "movies-identify-invalid");
    let root_record = create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");
    let canonical = std::fs::canonicalize(&movie).expect("movie canonicalizes");
    let draft = NewLibraryItem::new(
        root_record.id,
        LibraryItemType::Movie,
        "Fight Club (1999)",
        canonical.to_string_lossy().into_owned(),
    );
    let item = library.upsert_item(&draft).await.expect("movie inserts");

    mock.empty_detail.store(true, Ordering::SeqCst);
    let empty = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("empty detail");
    assert!(empty.title.trim().is_empty());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    let error = service
        .identify_item(
            item.id,
            IdentifyRequest {
                media_type: MediaType::Movie,
                tmdb_id: 0,
                season_number: None,
                episode_number: None,
                download_artwork: false,
                lock: true,
            },
        )
        .await
        .expect_err("invalid tmdb id");
    assert!(
        matches!(
            error,
            ScrapeError::InvalidInput {
                field: "tmdb_id",
                ..
            }
        ),
        "{error:?}"
    );

    mock.empty_detail.store(false, Ordering::SeqCst);
    let cached = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("cached detail");
    assert!(
        cached.title.trim().is_empty(),
        "validation failure must not clear the cache"
    );
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn scrape_path_without_tmdb_id_clears_empty_search_cache() {
    let (harness, mock, library, service) = setup("scrape-path-empty-search-cache").await;
    let root = root_dir(&harness, "movies");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");

    mock.empty_search.store(true, Ordering::SeqCst);
    service
        .scrape_path(&path_str(&movie), sidecar_options())
        .await
        .expect("empty search scrape");
    let hits_after_empty = mock.tmdb_hits.load(Ordering::SeqCst);
    assert!(hits_after_empty > 0);

    mock.empty_search.store(false, Ordering::SeqCst);
    let report = service
        .scrape_path(&path_str(&movie), sidecar_options())
        .await
        .expect("manual scrape without tmdb id");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    assert_eq!(report.items[0].title.as_deref(), Some("Fight Club"));
    assert!(
        mock.tmdb_hits.load(Ordering::SeqCst) > hits_after_empty,
        "manual scrape must refetch after an empty search was cached"
    );
}

#[tokio::test]
async fn scrape_path_explicit_tmdb_id_clears_empty_detail_cache() {
    let (harness, mock, library, service) = setup("scrape-path-empty-cache").await;
    let root = root_dir(&harness, "movies-explicit-empty");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");

    mock.empty_detail.store(true, Ordering::SeqCst);
    let empty = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("empty detail");
    assert!(empty.title.trim().is_empty());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    mock.empty_detail.store(false, Ordering::SeqCst);
    let report = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                media_type: Some(MediaType::Movie),
                tmdb_id: Some(550),
                download_artwork: false,
                storage_mode: ScrapeStorageMode::Sidecar,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("scrape with explicit tmdb id");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    assert_eq!(report.items[0].title.as_deref(), Some("Fight Club"));
    assert_eq!(
        mock.tmdb_hits.load(Ordering::SeqCst),
        2,
        "explicit tmdb_id scrape must clear empty L1 and refetch detail"
    );
}

#[tokio::test]
async fn scrape_path_explicit_tmdb_id_dry_run_keeps_cached_empty_detail() {
    let (harness, mock, library, service) = setup("scrape-path-empty-cache-dryrun").await;
    let root = root_dir(&harness, "movies-explicit-empty-dryrun");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");

    mock.empty_detail.store(true, Ordering::SeqCst);
    let empty = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("empty detail");
    assert!(empty.title.trim().is_empty());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    mock.empty_detail.store(false, Ordering::SeqCst);
    let report = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                media_type: Some(MediaType::Movie),
                tmdb_id: Some(550),
                dry_run: true,
                download_artwork: false,
                storage_mode: ScrapeStorageMode::Sidecar,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("dry-run scrape with explicit tmdb id");
    assert_eq!(report.failed, 0, "{:?}", report.items);
    assert_eq!(report.items.len(), 1);
    let cached = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("cached detail");
    assert!(
        cached.title.trim().is_empty(),
        "dry_run with explicit tmdb_id must not clear the cache"
    );
    assert_eq!(
        mock.tmdb_hits.load(Ordering::SeqCst),
        1,
        "dry_run must not refetch metadata"
    );
}

#[tokio::test]
async fn scrape_path_explicit_tmdb_id_all_complete_keeps_cached_empty_detail() {
    let (harness, mock, library, service) = setup("scrape-path-empty-cache-complete").await;
    let root = root_dir(&harness, "movies-explicit-empty-complete");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");
    write_file(&root.join("Fight Club (1999).nfo"), b"<movie/>");
    write_file(&root.join("poster.jpg"), b"poster");
    write_file(&root.join("fanart.jpg"), b"fanart");

    mock.empty_detail.store(true, Ordering::SeqCst);
    let empty = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("empty detail");
    assert!(empty.title.trim().is_empty());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    mock.empty_detail.store(false, Ordering::SeqCst);
    let report = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                media_type: Some(MediaType::Movie),
                tmdb_id: Some(550),
                download_artwork: true,
                storage_mode: ScrapeStorageMode::Sidecar,
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect("scrape with complete sidecar files");
    assert_eq!(report.skipped, 1, "{:?}", report.items);
    assert_eq!(report.items.len(), 1);
    let cached = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("cached detail");
    assert!(
        cached.title.trim().is_empty(),
        "all-complete scrape must not clear the cache"
    );
    assert_eq!(
        mock.tmdb_hits.load(Ordering::SeqCst),
        1,
        "all candidates complete must not refetch metadata"
    );
}

#[tokio::test]
async fn scrape_path_validation_failure_keeps_cached_empty_detail() {
    let (harness, mock, library, service) = setup("scrape-path-invalid-cache").await;
    let root = root_dir(&harness, "movies-explicit-invalid");
    create_root(&library, "Movies", LibraryRootKind::Movies, &root, true).await;
    let movie = root.join("Fight Club (1999).mkv");
    write_file(&movie, b"video-bytes");

    mock.empty_detail.store(true, Ordering::SeqCst);
    let empty = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("empty detail");
    assert!(empty.title.trim().is_empty());
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);

    let error = service
        .scrape_path(
            &path_str(&movie),
            ScrapeOptions {
                tmdb_id: Some(0),
                ..ScrapeOptions::default()
            },
        )
        .await
        .expect_err("invalid tmdb id");
    assert!(
        matches!(
            error,
            ScrapeError::InvalidInput {
                field: "tmdb_id",
                ..
            }
        ),
        "{error:?}"
    );

    mock.empty_detail.store(false, Ordering::SeqCst);
    let cached = harness
        .scraper
        .detail("tmdb", "550", Some("movie"))
        .await
        .expect("cached detail");
    assert!(
        cached.title.trim().is_empty(),
        "validation failure must not clear the cache"
    );
    assert_eq!(mock.tmdb_hits.load(Ordering::SeqCst), 1);
}
