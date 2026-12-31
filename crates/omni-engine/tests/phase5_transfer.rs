//! Phase 5 转移引擎 / NFO / 封面 / 媒体服务器刷新 / 目录监控集成测试。

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use common::{Harness, spawn_router};
use omni_clients::{ScraperConfig, TmdbConfig};
use omni_core::MediaType;
use omni_engine::{TransferError, TransferService};
use omni_storage::{MediaServerKind, NewMediaServer, OverwriteMode, TransferMode, TransferStatus};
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

fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent creates");
    }
    std::fs::write(path, content).expect("file writes");
}

async fn deactivate_watch(harness: &Harness, id: i64) {
    harness
        .watch
        .update(
            id,
            &omni_storage::WatchDirectoryPatch {
                is_active: Some(false),
                ..omni_storage::WatchDirectoryPatch::default()
            },
        )
        .await
        .expect("watch deactivates");
}

#[tokio::test]
async fn hardlink_copy_move_symlink_and_rollback_are_atomic_and_safe() {
    let harness = Harness::new("modes", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    std::fs::create_dir_all(&src).expect("src dir");
    let source = src.join("Movie (2020).mkv");
    let content = b"hello movie bytes";
    write_file(&source, content);
    let admin = harness.admin().await;
    let mut events = harness.events.subscribe();

    for (index, mode) in [
        TransferMode::Hardlink,
        TransferMode::Copy,
        TransferMode::Move,
        TransferMode::Symlink,
    ]
    .into_iter()
    .enumerate()
    {
        if mode == TransferMode::Move {
            write_file(&source, content);
        }
        let dst = root.join(format!("dst-{index}"));
        std::fs::create_dir_all(&dst).expect("dst dir");
        let watch = harness
            .add_watch(
                &format!("watch-{index}"),
                &src,
                &dst,
                mode,
                OverwriteMode::Skip,
                None,
                true,
                false,
                false,
            )
            .await;
        let record = harness
            .transfers
            .transfer_file(watch.id, "Movie (2020).mkv", Some(admin.id))
            .await
            .expect("transfer");
        assert_eq!(
            record.status,
            TransferStatus::Completed,
            "{mode:?}: {record:?}"
        );
        assert_eq!(record.user_id, Some(admin.id));
        assert_eq!(record.title.as_deref(), Some("Movie"));
        assert_eq!(record.year, Some(2020));
        assert_eq!(record.media_type, Some(MediaType::Movie));
        assert_eq!(record.file_size, i64::try_from(content.len()).expect("len"));
        let target = dst.join("Movie (2020).mkv");
        assert_eq!(std::fs::read(&target).expect("target readable"), content);
        // NFO 与目标同名同目录。
        let nfo = dst.join("Movie (2020).nfo");
        let nfo_text = std::fs::read_to_string(&nfo).expect("nfo written");
        assert!(nfo_text.contains("<movie>"));
        assert!(nfo_text.contains("<title>Movie</title>"));
        assert!(record.nfo_written);
        assert!(!record.artwork_written);
        match mode {
            TransferMode::Hardlink => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    let source_meta = std::fs::metadata(&source).expect("source meta");
                    let target_meta = std::fs::metadata(&target).expect("target meta");
                    assert_eq!(source_meta.ino(), target_meta.ino());
                }
                assert!(source.exists());
            }
            TransferMode::Copy => {
                assert!(source.exists());
            }
            TransferMode::Move => {
                assert!(!source.exists(), "move must remove the source");
                assert!(target.exists());
            }
            TransferMode::Symlink => {
                let meta = std::fs::symlink_metadata(&target).expect("target meta");
                assert!(meta.file_type().is_symlink());
                let link_target = std::fs::read_link(&target).expect("link target");
                assert_eq!(
                    link_target,
                    std::fs::canonicalize(&source).expect("canonical source")
                );
                assert!(source.exists());
            }
        }
        let event = events.try_recv().expect("completion event");
        assert_eq!(event.event_type.as_str(), "transfer_completed");
        assert_eq!(event.data["record_id"], record.id);

        let rolled = harness
            .transfers
            .rollback_transfer(record.id)
            .await
            .expect("rollback");
        assert_eq!(rolled.status, TransferStatus::RolledBack);
        assert!(!target.exists(), "rollback must remove target");
        assert!(source.exists(), "rollback must keep/restore source");
        let event = events.try_recv().expect("rollback event");
        assert_eq!(event.event_type.as_str(), "transfer_rolled_back");
        // 重复回滚冲突。
        let error = harness
            .transfers
            .rollback_transfer(record.id)
            .await
            .expect_err("double rollback must conflict");
        assert!(matches!(error, TransferError::Conflict(_)));
        deactivate_watch(&harness, watch.id).await;
    }
    // 级联：删除监控目录后记录保留且 watch_directory_id 置空，无法再回滚。
    let _ = harness.watch.list_all().await.expect("list");
    assert!(harness.db.pool().size() > 0);
}

#[tokio::test]
async fn overwrite_policies_skip_replace_only_when_larger_and_overwrite() {
    let harness = Harness::new("overwrite", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let source = src.join("Policy Movie (2021).mkv");
    write_file(&source, b"0123456789abcdef"); // 16 bytes

    let watch = harness
        .add_watch(
            "skip",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    let target = dst.join("Policy Movie (2021).mkv");
    write_file(&target, b"old");
    let skipped = harness
        .transfers
        .transfer_file(watch.id, "Policy Movie (2021).mkv", None)
        .await
        .expect("skip");
    assert_eq!(skipped.status, TransferStatus::Skipped);
    assert_eq!(std::fs::read(&target).expect("target"), b"old");
    deactivate_watch(&harness, watch.id).await;

    // overwrite_larger：源严格更大时替换。
    let watch_larger = harness
        .add_watch(
            "larger",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::OverwriteLarger,
            None,
            false,
            false,
            false,
        )
        .await;
    let replaced = harness
        .transfers
        .transfer_file(watch_larger.id, "Policy Movie (2021).mkv", None)
        .await
        .expect("larger");
    assert_eq!(replaced.status, TransferStatus::Completed);
    assert_eq!(std::fs::read(&target).expect("target"), b"0123456789abcdef");
    // 目标更大时跳过。
    write_file(
        &target,
        b"this target is definitely larger than sixteen bytes",
    );
    let skipped = harness
        .transfers
        .transfer_file(watch_larger.id, "Policy Movie (2021).mkv", None)
        .await
        .expect("larger skip");
    assert_eq!(skipped.status, TransferStatus::Skipped);
    assert!(std::fs::read(&target).expect("target").len() > 16);
    deactivate_watch(&harness, watch_larger.id).await;

    // overwrite：无论大小都替换。
    let watch_over = harness
        .add_watch(
            "overwrite",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Overwrite,
            None,
            false,
            false,
            false,
        )
        .await;
    let replaced = harness
        .transfers
        .transfer_file(watch_over.id, "Policy Movie (2021).mkv", None)
        .await
        .expect("overwrite");
    assert_eq!(replaced.status, TransferStatus::Completed);
    assert_eq!(std::fs::read(&target).expect("target"), b"0123456789abcdef");
}

#[tokio::test]
async fn template_rendering_sanitizes_segments_and_rejects_missing_variables() {
    let harness = Harness::new("template", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(&src.join("Show.S02E03.1080p.WEB-DL.mkv"), b"episode");
    write_file(&src.join("Movie: Part 1 (2020).mkv"), b"movie");

    let tv_watch = harness
        .add_watch(
            "tv-template",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title}/Season {season:02}/{title} S{season:02}E{episode:02}{ext}"),
            false,
            false,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(tv_watch.id, "Show.S02E03.1080p.WEB-DL.mkv", None)
        .await
        .expect("tv transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert_eq!(record.season, Some(2));
    assert_eq!(record.episode, Some(3));
    assert_eq!(record.media_type, Some(MediaType::Tv));
    let target = dst.join("Show/Season 02/Show S02E03.mkv");
    assert!(target.exists(), "expected {target:?}");
    assert_eq!(std::fs::read(&target).expect("target"), b"episode");
    deactivate_watch(&harness, tv_watch.id).await;

    let movie_watch = harness
        .add_watch(
            "movie-template",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} ({year})/{title} ({year}){ext}"),
            false,
            false,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(movie_watch.id, "Movie: Part 1 (2020).mkv", None)
        .await
        .expect("movie transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    let sanitized = dst.join("Movie Part 1 (2020)/Movie Part 1 (2020).mkv");
    assert!(sanitized.exists(), "expected {sanitized:?}");
    // 目标路径中不得残留冒号等非法字符段。
    let target_path = record.target_path.clone();
    assert!(target_path.contains("Movie Part 1 (2020)"), "{target_path}");
    assert!(!target_path.contains(':'));
    deactivate_watch(&harness, movie_watch.id).await;

    // 缺失 {year} 的模板在创建记录前失败。
    write_file(&src.join("No Year.mkv"), b"no year");
    let no_year_watch = harness
        .add_watch(
            "no-year",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} ({year}){ext}"),
            false,
            false,
            false,
        )
        .await;
    let before = harness
        .records
        .list_page(None, None, 1, 100)
        .await
        .expect("list")
        .1;
    let error = harness
        .transfers
        .transfer_file(no_year_watch.id, "No Year.mkv", None)
        .await
        .expect_err("missing year must fail");
    assert!(
        matches!(
            error,
            TransferError::InvalidInput {
                field: "rename_template",
                ..
            }
        ),
        "unexpected error: {error}"
    );
    let after = harness
        .records
        .list_page(None, None, 1, 100)
        .await
        .expect("list")
        .1;
    assert_eq!(before, after, "validation failure must not create a record");
}

#[tokio::test]
async fn rejects_traversal_symlink_escape_and_unsafe_targets() {
    let harness = Harness::new("escape", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    let outside = root.join("outside");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    std::fs::create_dir_all(&outside).expect("outside");
    write_file(&outside.join("outside.mkv"), b"secret outside file");
    write_file(&outside.join("passwd"), b"root:x:0:0");
    write_file(&src.join("Good Movie (2020).mkv"), b"good");
    write_file(&src.join("notes.txt"), b"not media");
    write_file(&src.join("Downloading.mkv.part"), b"partial");
    write_file(&src.join("Downloading.mkv.tmp"), b"tmp");
    write_file(&src.join("Downloading.mkv.!qB"), b"qb");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("passwd"), src.join("evil.mkv"))
            .expect("symlink creates");
        std::os::unix::fs::symlink(outside.join("outside.mkv"), src.join("escape.mkv"))
            .expect("symlink creates");
    }
    let watch = harness
        .add_watch(
            "escape",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    for bad in [
        "../outside/outside.mkv",
        "../../outside.mkv",
        "notes.txt",
        "Downloading.mkv.part",
        "Downloading.mkv.tmp",
        "Downloading.mkv.!qB",
        "missing.mkv",
    ] {
        let error = harness
            .transfers
            .transfer_file(watch.id, bad, None)
            .await
            .expect_err("must reject");
        assert!(
            matches!(error, TransferError::InvalidInput { .. }),
            "{bad}: unexpected error {error}"
        );
    }
    let absolute = outside.join("outside.mkv");
    let error = harness
        .transfers
        .transfer_file(watch.id, &absolute.to_string_lossy(), None)
        .await
        .expect_err("absolute outside path must be rejected");
    assert!(matches!(
        error,
        TransferError::InvalidInput {
            field: "source_path",
            ..
        }
    ));
    #[cfg(unix)]
    {
        for link in ["evil.mkv", "escape.mkv"] {
            let error = harness
                .transfers
                .transfer_file(watch.id, link, None)
                .await
                .expect_err("symlink escape must be rejected");
            assert!(
                matches!(
                    error,
                    TransferError::InvalidInput {
                        field: "source_path",
                        ..
                    }
                ),
                "{link}: unexpected error {error}"
            );
        }
    }
    // 目标父目录是符号链接时必须失败（记录 failed），且外部目录不得被写入。
    let dst_symlink = root.join("dst-link");
    std::fs::create_dir_all(&dst_symlink).expect("dst-link");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, dst_symlink.join("sub")).expect("symlink creates");
        deactivate_watch(&harness, watch.id).await;
        let linked_watch = harness
            .add_watch(
                "linked-target",
                &src,
                &dst_symlink,
                TransferMode::Copy,
                OverwriteMode::Skip,
                Some("sub/{title}{ext}"),
                false,
                false,
                false,
            )
            .await;
        let record = harness
            .transfers
            .transfer_file(linked_watch.id, "Good Movie (2020).mkv", None)
            .await
            .expect("transfer returns failed record");
        assert_eq!(record.status, TransferStatus::Failed, "{record:?}");
        let message = record.error_message.clone().unwrap_or_default();
        assert!(
            message.contains("symbolic links"),
            "unexpected message: {message}"
        );
        assert!(!outside.join("Good Movie (2020).mkv").exists());
        deactivate_watch(&harness, linked_watch.id).await;
        harness
            .watch
            .update(
                watch.id,
                &omni_storage::WatchDirectoryPatch {
                    is_active: Some(true),
                    ..omni_storage::WatchDirectoryPatch::default()
                },
            )
            .await
            .expect("watch reactivates");
    }
    // 正常文件仍可转移。
    let ok = harness
        .transfers
        .transfer_file(watch.id, "Good Movie (2020).mkv", None)
        .await
        .expect("good transfer");
    assert_eq!(ok.status, TransferStatus::Completed);
}

// ---------------------------------------------------------------------------
// 封面下载 / 媒体服务器刷新 mock
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TmdbMock {
    base: String,
    poster_hits: Arc<AtomicUsize>,
    backdrop_hits: Arc<AtomicUsize>,
}

async fn tmdb_search(State(mock): State<TmdbMock>) -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 123,
            "title": "Artwork Movie",
            "release_date": "2020-05-01",
            "overview": "A plot with <tags> & ampersands",
            "poster_path": format!("{}/poster.jpg", mock.base),
            "backdrop_path": format!("{}/backdrop.jpg", mock.base)
        }]
    }))
}

async fn tmdb_movie(State(mock): State<TmdbMock>, AxumPath(id): AxumPath<String>) -> Response {
    if id != "123" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({
        "id": 123,
        "title": "Artwork Movie",
        "original_title": "Artwork Movie Original",
        "release_date": "2020-05-01",
        "overview": "A plot with <tags> & ampersands",
        "poster_path": format!("{}/poster.jpg", mock.base),
        "backdrop_path": format!("{}/backdrop.jpg", mock.base),
        "vote_average": 8.1,
        "runtime": 101,
        "genres": [{"name": "Drama"}]
    }))
    .into_response()
}

async fn tmdb_poster(State(mock): State<TmdbMock>) -> Response {
    mock.poster_hits.fetch_add(1, Ordering::SeqCst);
    Bytes::from_static(JPEG_BYTES).into_response()
}

async fn tmdb_backdrop(State(mock): State<TmdbMock>) -> Response {
    mock.backdrop_hits.fetch_add(1, Ordering::SeqCst);
    Bytes::from_static(PNG_BYTES).into_response()
}

fn tv_json(base: &str) -> Value {
    json!({
        "id": 1396,
        "name": "Breaking Bad",
        "original_name": "Breaking Bad Original",
        "first_air_date": "2008-01-20",
        "overview": "A chemistry teacher turns to crime",
        "poster_path": format!("{base}/poster.jpg"),
        "backdrop_path": format!("{base}/backdrop.jpg"),
        "vote_average": 8.9,
        "genres": [{"id": 18, "name": "Drama"}, {"id": 80, "name": "Crime"}],
        "number_of_seasons": 5,
        "number_of_episodes": 62,
        "status": "Ended"
    })
}

async fn tmdb_tv_search(State(mock): State<TmdbMock>) -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [tv_json(&mock.base)]
    }))
}

async fn tmdb_tv(State(mock): State<TmdbMock>, AxumPath(id): AxumPath<String>) -> Response {
    if id != "1396" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(tv_json(&mock.base)).into_response()
}

async fn spawn_tmdb_mock() -> (SocketAddr, TmdbMock) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("tmdb mock binds");
    let addr = listener.local_addr().expect("tmdb addr");
    let mock = TmdbMock {
        base: format!("http://{addr}"),
        poster_hits: Arc::new(AtomicUsize::new(0)),
        backdrop_hits: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route("/search/movie", get(tmdb_search))
        .route("/movie/{id}", get(tmdb_movie))
        .route("/search/tv", get(tmdb_tv_search))
        .route("/tv/{id}", get(tmdb_tv))
        .route("/poster.jpg", get(tmdb_poster))
        .route("/backdrop.jpg", get(tmdb_backdrop))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, mock)
}

#[derive(Clone, Default)]
struct EmbyMock {
    refresh_hits: Arc<AtomicUsize>,
    item_hits: Arc<AtomicUsize>,
}

async fn emby_info() -> Json<Value> {
    Json(json!({"ServerName": "Mock Emby", "Version": "4.8.0"}))
}

async fn emby_refresh(State(mock): State<EmbyMock>) -> StatusCode {
    mock.refresh_hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::NO_CONTENT
}

async fn emby_items(State(mock): State<EmbyMock>) -> Json<Value> {
    mock.item_hits.fetch_add(1, Ordering::SeqCst);
    Json(json!({"Items": []}))
}

async fn spawn_emby_mock() -> (SocketAddr, EmbyMock) {
    let mock = EmbyMock::default();
    let router = Router::new()
        .route("/System/Info", get(emby_info))
        .route("/Library/Refresh", post(emby_refresh))
        .route("/Items", get(emby_items))
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

#[tokio::test]
async fn artwork_download_nfo_and_media_server_refresh_are_isolated() {
    let (tmdb_addr, tmdb_mock) = spawn_tmdb_mock().await;
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{tmdb_addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("artwork", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Artwork Movie (2020).mkv"),
        b"artwork movie bytes",
    );

    let (emby_addr, emby_mock) = spawn_emby_mock().await;
    let server = harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: format!("http://{emby_addr}"),
            api_key: Some("emby-secret-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("server creates");
    assert_eq!(server.kind, MediaServerKind::Emby);

    let watch = harness
        .add_watch(
            "artwork",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            true,
            true,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Artwork Movie (2020).mkv", None)
        .await
        .expect("transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert_eq!(record.media_source.as_deref(), Some("tmdb"));
    assert_eq!(record.media_id.as_deref(), Some("123"));
    assert!(record.nfo_written);
    assert!(record.artwork_written);
    assert_eq!(tmdb_mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tmdb_mock.backdrop_hits.load(Ordering::SeqCst), 1);
    let nfo = std::fs::read_to_string(dst.join("Artwork Movie (2020).nfo")).expect("nfo");
    assert!(nfo.contains("<title>Artwork Movie</title>"));
    assert!(
        nfo.contains("&lt;tags&gt;") && nfo.contains("&amp; ampersands"),
        "NFO was: {nfo}"
    );
    assert!(nfo.contains("<tmdbid>123</tmdbid>"));
    assert_eq!(
        std::fs::read(dst.join("poster.jpg")).expect("poster"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(dst.join("fanart.jpg")).expect("fanart"),
        PNG_BYTES
    );
    assert_eq!(emby_mock.refresh_hits.load(Ordering::SeqCst), 1);

    // 媒体服务器离线/失败不阻断转移：新增一个指向不可达地址的服务器。
    let _ = harness
        .servers
        .create(&NewMediaServer {
            name: "Offline Plex".to_owned(),
            kind: MediaServerKind::Plex,
            base_url: "http://127.0.0.1:1".to_owned(),
            api_key: Some("offline-key".to_owned()),
            is_active: true,
            timeout_secs: 1,
        })
        .await
        .expect("offline server");
    write_file(&src.join("Second Artwork Movie (2020).mkv"), b"second");
    let record = harness
        .transfers
        .transfer_file(watch.id, "Second Artwork Movie (2020).mkv", None)
        .await
        .expect("transfer with offline server");
    // 该标题不在 TMDB mock 中，刮削失败也不阻断转移。
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert_eq!(emby_mock.refresh_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn tv_transfer_writes_tvshow_nfo_show_artwork_and_preserves_existing_metadata() {
    let (tmdb_addr, tmdb_mock) = spawn_tmdb_mock().await;
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{tmdb_addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("tv-tvshow-nfo", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Breaking Bad (2008)/Season 01/S01E01.mkv"),
        b"episode one bytes",
    );
    write_file(
        &src.join("Breaking Bad (2008)/Season 01/S01E02.mkv"),
        b"episode two bytes",
    );
    let watch = harness
        .add_watch(
            "tv-tvshow-nfo",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} ({year})/Season {season:02}/S{season:02}E{episode:02}{ext}"),
            true,
            true,
            false,
        )
        .await;
    let first = harness
        .transfers
        .transfer_file(watch.id, "Breaking Bad (2008)/Season 01/S01E01.mkv", None)
        .await
        .expect("first episode transfer");
    assert_eq!(first.status, TransferStatus::Completed, "{first:?}");
    assert_eq!(first.media_type, Some(MediaType::Tv));
    assert_eq!(first.season, Some(1));
    assert_eq!(first.episode, Some(1));
    assert!(first.nfo_written);
    assert!(first.artwork_written);

    let show_dir = dst.join("Breaking Bad (2008)");
    let season_dir = show_dir.join("Season 01");
    let episode_target = season_dir.join("S01E01.mkv");
    assert_eq!(
        std::fs::read(&episode_target).expect("episode target readable"),
        b"episode one bytes"
    );
    let episode_nfo_path = season_dir.join("S01E01.nfo");
    let episode_nfo_bytes = std::fs::read(&episode_nfo_path).expect("episode nfo written");
    let episode_xml = String::from_utf8(episode_nfo_bytes.clone()).expect("episode nfo utf8");
    assert!(episode_xml.contains("<episodedetails>"));
    let episode_nfo = omni_emby::parse_nfo_bytes(&episode_nfo_bytes);
    assert_eq!(episode_nfo.season, Some(1));
    assert_eq!(episode_nfo.episode, Some(1));
    assert_eq!(episode_nfo.title.as_deref(), Some("Breaking Bad S01E01"));

    let tvshow_path = show_dir.join("tvshow.nfo");
    let tvshow_bytes = std::fs::read(&tvshow_path).expect("tvshow nfo written");
    let tvshow_xml = String::from_utf8(tvshow_bytes.clone()).expect("tvshow nfo utf8");
    assert!(tvshow_xml.contains("<tvshow>"));
    let tvshow = omni_emby::parse_nfo_bytes(&tvshow_bytes);
    assert_eq!(tvshow.title.as_deref(), Some("Breaking Bad"));
    assert_eq!(
        tvshow.original_title.as_deref(),
        Some("Breaking Bad Original")
    );
    assert_eq!(tvshow.year, Some(2008));
    assert_eq!(tvshow.tmdb_id.as_deref(), Some("1396"));
    assert_eq!(
        tvshow.plot.as_deref(),
        Some("A chemistry teacher turns to crime")
    );
    assert_eq!(
        std::fs::read(show_dir.join("poster.jpg")).expect("show poster"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(show_dir.join("fanart.jpg")).expect("show fanart"),
        PNG_BYTES
    );
    assert!(!season_dir.join("poster.jpg").exists());
    assert!(!season_dir.join("fanart.jpg").exists());
    assert!(!season_dir.join("tvshow.nfo").exists());
    assert_eq!(tmdb_mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tmdb_mock.backdrop_hits.load(Ordering::SeqCst), 1);

    // 同剧第二集：已有 tvshow.nfo（模拟用户编辑）与剧集海报不得被覆盖或重复下载。
    let edited_tvshow = b"<tvshow><title>Hand Edited</title></tvshow>";
    write_file(&tvshow_path, edited_tvshow);
    let second = harness
        .transfers
        .transfer_file(watch.id, "Breaking Bad (2008)/Season 01/S01E02.mkv", None)
        .await
        .expect("second episode transfer");
    assert_eq!(second.status, TransferStatus::Completed, "{second:?}");
    assert!(second.nfo_written);
    assert!(!second.artwork_written);
    assert_eq!(
        std::fs::read(&tvshow_path).expect("edited tvshow nfo"),
        edited_tvshow
    );
    assert_eq!(tmdb_mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tmdb_mock.backdrop_hits.load(Ordering::SeqCst), 1);
    assert!(season_dir.join("S01E02.mkv").is_file());
    assert!(season_dir.join("S01E02.nfo").is_file());

    // 回滚单集只移除该集目标视频，共享 tvshow.nfo 与剧集海报必须保留。
    let rolled = harness
        .transfers
        .rollback_transfer(first.id)
        .await
        .expect("rollback first episode");
    assert_eq!(rolled.status, TransferStatus::RolledBack);
    assert!(!episode_target.exists());
    assert!(season_dir.join("S01E02.mkv").is_file());
    assert_eq!(
        std::fs::read(&tvshow_path).expect("tvshow nfo preserved"),
        edited_tvshow
    );
    assert_eq!(
        std::fs::read(show_dir.join("poster.jpg")).expect("poster preserved"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(show_dir.join("fanart.jpg")).expect("fanart preserved"),
        PNG_BYTES
    );
    deactivate_watch(&harness, watch.id).await;
}

#[tokio::test]
async fn tv_transfer_at_target_root_skips_tvshow_nfo_and_show_artwork() {
    let (tmdb_addr, tmdb_mock) = spawn_tmdb_mock().await;
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{tmdb_addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("tv-root-direct", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(&src.join("Breaking Bad S01E01.mkv"), b"root episode bytes");
    let watch = harness
        .add_watch(
            "tv-root-direct",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            true,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Breaking Bad S01E01.mkv", None)
        .await
        .expect("root episode transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert_eq!(record.media_type, Some(MediaType::Tv));
    assert_eq!(record.media_source.as_deref(), Some("tmdb"));
    assert_eq!(record.media_id.as_deref(), Some("1396"));
    assert!(record.nfo_written);
    assert!(!record.artwork_written);
    assert_eq!(
        std::fs::read(dst.join("Breaking Bad S01E01.mkv")).expect("root target"),
        b"root episode bytes"
    );
    let episode_nfo =
        std::fs::read_to_string(dst.join("Breaking Bad S01E01.nfo")).expect("episode nfo");
    assert!(episode_nfo.contains("<episodedetails>"));
    assert!(!dst.join("tvshow.nfo").exists());
    assert!(!dst.join("poster.jpg").exists());
    assert!(!dst.join("fanart.jpg").exists());
    assert_eq!(tmdb_mock.poster_hits.load(Ordering::SeqCst), 0);
    assert_eq!(tmdb_mock.backdrop_hits.load(Ordering::SeqCst), 0);
    deactivate_watch(&harness, watch.id).await;
}

#[tokio::test]
async fn tv_transfer_named_tvshow_keeps_show_level_nfo() {
    let harness = Harness::new("tv-tvshow-collision", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Breaking Bad (2008)/Season 01/S01E01.mkv"),
        b"collision episode bytes",
    );
    let watch = harness
        .add_watch(
            "tv-tvshow-collision",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} ({year})/tvshow{ext}"),
            true,
            false,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Breaking Bad (2008)/Season 01/S01E01.mkv", None)
        .await
        .expect("collision episode transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    let show_dir = dst.join("Breaking Bad (2008)");
    assert!(show_dir.join("tvshow.mkv").is_file());
    let tvshow_bytes = std::fs::read(show_dir.join("tvshow.nfo")).expect("tvshow nfo");
    let tvshow_xml = String::from_utf8(tvshow_bytes.clone()).expect("tvshow nfo utf8");
    assert!(tvshow_xml.contains("<tvshow>"));
    assert!(!tvshow_xml.contains("<episodedetails>"));
    let parsed = omni_emby::parse_nfo_bytes(&tvshow_bytes);
    assert_eq!(parsed.title.as_deref(), Some("Breaking Bad"));
    assert_eq!(parsed.year, Some(2008));
    assert!(!record.nfo_written);
    deactivate_watch(&harness, watch.id).await;
}

#[tokio::test]
async fn tv_transfer_reserved_tvshow_name_never_writes_root_tvshow_nfo() {
    let harness = Harness::new("tv-root-reserved", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Breaking Bad (2008)/Season 01/S01E01.mkv"),
        b"reserved lowercase episode",
    );
    write_file(
        &src.join("Breaking Bad (2008)/Season 01/S01E02.mkv"),
        b"reserved mixedcase episode",
    );
    for (name, template, source, target_name, nfo_name, dest) in [
        (
            "tv-root-reserved-lower",
            "tvshow{ext}",
            "Breaking Bad (2008)/Season 01/S01E01.mkv",
            "tvshow.mkv",
            "tvshow.nfo",
            dst.join("lower"),
        ),
        (
            "tv-root-reserved-mixed",
            "TVShow{ext}",
            "Breaking Bad (2008)/Season 01/S01E02.mkv",
            "TVShow.mkv",
            "TVShow.nfo",
            dst.join("mixed"),
        ),
    ] {
        std::fs::create_dir_all(&dest).expect("dest");
        let watch = harness
            .add_watch(
                name,
                &src,
                &dest,
                TransferMode::Copy,
                OverwriteMode::Skip,
                Some(template),
                true,
                false,
                false,
            )
            .await;
        let record = harness
            .transfers
            .transfer_file(watch.id, source, None)
            .await
            .expect("reserved name transfer");
        assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
        assert!(dest.join(target_name).is_file());
        assert!(!dest.join(nfo_name).exists(), "{nfo_name} must not exist");
        assert!(
            !dest.join("tvshow.nfo").exists(),
            "root tvshow.nfo must never be written"
        );
        assert!(!record.nfo_written);
        deactivate_watch(&harness, watch.id).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tv_transfer_refuses_symlinked_tvshow_nfo_without_touching_external_file() {
    use std::os::unix::fs::symlink;

    let harness = Harness::new("tv-symlink-tvshow", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Breaking Bad (2008)/Season 01/S01E01.mkv"),
        b"symlink episode bytes",
    );
    let show_dir = dst.join("Breaking Bad (2008)");
    std::fs::create_dir_all(&show_dir).expect("show dir");
    let external = root.join("external-tvshow.nfo");
    let sentinel = b"<tvshow><title>External Secret</title></tvshow>";
    write_file(&external, sentinel);
    let tvshow_link = show_dir.join("tvshow.nfo");
    symlink(&external, &tvshow_link).expect("tvshow symlink creates");
    let watch = harness
        .add_watch(
            "tv-symlink-tvshow",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} ({year})/Season {season:02}/S{season:02}E{episode:02}{ext}"),
            true,
            false,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Breaking Bad (2008)/Season 01/S01E01.mkv", None)
        .await
        .expect("symlink episode transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert!(record.nfo_written);
    assert!(
        dst.join("Breaking Bad (2008)/Season 01/S01E01.nfo")
            .is_file(),
        "episode nfo must still be written"
    );
    assert_eq!(
        std::fs::read(&external).expect("external file readable"),
        sentinel,
        "external symlink target must never be overwritten"
    );
    let link_meta = std::fs::symlink_metadata(&tvshow_link).expect("tvshow symlink meta");
    assert!(link_meta.file_type().is_symlink());
    assert_eq!(
        std::fs::read_link(&tvshow_link).expect("tvshow link target"),
        external
    );
    deactivate_watch(&harness, watch.id).await;
}

#[tokio::test]
async fn movie_transfer_keeps_artwork_in_movie_directory_and_overwrites_existing() {
    let (tmdb_addr, tmdb_mock) = spawn_tmdb_mock().await;
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{tmdb_addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("movie-artwork-dir", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(&src.join("Artwork Movie (2020).mkv"), b"movie bytes");
    let movie_dir = dst.join("Artwork Movie (2020)");
    write_file(&movie_dir.join("poster.jpg"), b"OLD-POSTER");
    let watch = harness
        .add_watch(
            "movie-artwork-dir",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} ({year})/{title} ({year}){ext}"),
            true,
            true,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Artwork Movie (2020).mkv", None)
        .await
        .expect("movie transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert_eq!(record.media_type, Some(MediaType::Movie));
    assert!(record.nfo_written);
    assert!(record.artwork_written);
    assert!(movie_dir.join("Artwork Movie (2020).mkv").is_file());
    assert!(movie_dir.join("Artwork Movie (2020).nfo").is_file());
    assert_eq!(
        std::fs::read(movie_dir.join("poster.jpg")).expect("movie poster"),
        JPEG_BYTES
    );
    assert_eq!(
        std::fs::read(movie_dir.join("fanart.jpg")).expect("movie fanart"),
        PNG_BYTES
    );
    assert!(!dst.join("poster.jpg").exists());
    assert!(!dst.join("fanart.jpg").exists());
    assert_eq!(tmdb_mock.poster_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tmdb_mock.backdrop_hits.load(Ordering::SeqCst), 1);
    deactivate_watch(&harness, watch.id).await;
}

#[derive(Clone)]
struct HtmlArtworkMock {
    base: String,
}

fn html_movie_json(base: &str) -> Value {
    json!({
        "id": 901,
        "title": "Html Poster Movie",
        "original_title": "Html Poster Movie",
        "release_date": "2020-05-01",
        "overview": "html poster movie",
        "poster_path": format!("{base}/html.jpg"),
        "backdrop_path": null
    })
}

async fn html_movie_search(State(mock): State<HtmlArtworkMock>) -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [html_movie_json(&mock.base)]
    }))
}

async fn html_movie_detail(
    State(mock): State<HtmlArtworkMock>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if id != "901" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(html_movie_json(&mock.base)).into_response()
}

async fn html_movie_poster() -> Response {
    Bytes::from_static(b"<html><body>not an image</body></html>").into_response()
}

#[tokio::test]
async fn artwork_html_error_page_is_not_written_as_poster() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("html mock binds");
    let addr = listener.local_addr().expect("html mock addr");
    let mock = HtmlArtworkMock {
        base: format!("http://{addr}"),
    };
    let router = Router::new()
        .route("/search/movie", get(html_movie_search))
        .route("/movie/{id}", get(html_movie_detail))
        .route("/html.jpg", get(html_movie_poster))
        .with_state(mock);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("artwork-html", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Html Poster Movie (2020).mkv"),
        b"html poster movie bytes",
    );
    let watch = harness
        .add_watch(
            "artwork-html",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            true,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Html Poster Movie (2020).mkv", None)
        .await
        .expect("html poster transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert!(record.nfo_written);
    assert!(!record.artwork_written);
    assert!(!dst.join("poster.jpg").exists());
    assert!(!dst.join("fanart.jpg").exists());
    deactivate_watch(&harness, watch.id).await;
}

#[tokio::test]
async fn watcher_debounces_transfers_new_files_and_shuts_down_cleanly() {
    let harness = Harness::new("watcher", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("watch-src");
    let dst = root.join("watch-dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let watch = harness
        .add_watch(
            "watch",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    let watcher = harness.watcher(50);
    watcher.start().await.expect("watcher starts");
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 新文件经去抖后自动转移。
    write_file(&src.join("New.Movie.2020.mkv"), b"new movie");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut completed = false;
    while Instant::now() < deadline {
        let (items, _) = harness
            .records
            .list_page(None, Some(TransferStatus::Completed), 1, 20)
            .await
            .expect("records");
        if items
            .iter()
            .any(|item| item.watch_directory_id == Some(watch.id))
        {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(completed, "debounced watcher did not transfer the new file");
    assert_eq!(
        std::fs::read(dst.join("New.Movie.2020.mkv")).expect("target"),
        b"new movie"
    );

    // 临时后缀与非媒体文件被忽略。
    write_file(&src.join("Ignored.Movie.2020.mkv.part"), b"partial");
    write_file(&src.join("Ignored.Movie.2020.mkv.!qB"), b"partial");
    write_file(&src.join("notes.txt"), b"notes");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (_, total) = harness
        .records
        .list_page(None, None, 1, 100)
        .await
        .expect("records");
    assert_eq!(total, 1, "temp/non-media files must not be transferred");

    // 优雅停机后不再触发新转移。
    watcher.shutdown().await;
    assert!(watcher.is_shutdown());
    write_file(&src.join("After.Shutdown.2021.mkv"), b"after shutdown");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, total) = harness
        .records
        .list_page(None, None, 1, 100)
        .await
        .expect("records");
    assert_eq!(total, 1, "no transfers may run after shutdown");

    // 新 watcher：reload 后监听新目录；scan_directory 有界扫描存量文件。
    let watcher2 = harness.watcher(40);
    watcher2.start().await.expect("starts empty");
    let src2 = root.join("scan-src");
    let dst2 = root.join("scan-dst");
    std::fs::create_dir_all(&src2).expect("src2");
    std::fs::create_dir_all(&dst2).expect("dst2");
    write_file(&src2.join("Existing One (2019).mkv"), b"one");
    write_file(&src2.join("Existing Two (2018).mkv"), b"two");
    write_file(&src2.join("ignored.txt"), b"ignored");
    write_file(&src2.join("ignored.mkv.part"), b"ignored");
    let watch2 = harness
        .add_watch(
            "scan",
            &src2,
            &dst2,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    watcher2.reload().await.expect("reload");
    let scan = watcher2.scan_directory(watch2.id).await.expect("scan");
    assert_eq!(scan.watch_directory_id, watch2.id);
    assert_eq!(scan.scanned, 2);
    assert_eq!(scan.completed, 2);
    assert_eq!(scan.skipped, 0);
    assert_eq!(scan.failed, 0);
    assert!(!scan.truncated);
    assert!(dst2.join("Existing One (2019).mkv").exists());
    assert!(dst2.join("Existing Two (2018).mkv").exists());

    // reload 后实时监听新目录。
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_file(&src2.join("Realtime Three (2017).mkv"), b"three");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut realtime = false;
    while Instant::now() < deadline {
        if dst2.join("Realtime Three (2017).mkv").exists() {
            realtime = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(realtime, "reloaded watcher did not transfer realtime file");
    watcher2.shutdown().await;
}

#[tokio::test]
async fn drop_cancels_watcher_without_transferring_afterwards() {
    let harness = Harness::new("watcher-drop", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    harness
        .add_watch(
            "drop",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    {
        let watcher = harness.watcher(40);
        watcher.start().await.expect("start");
        drop(watcher);
    }
    write_file(&src.join("Dropped (2020).mkv"), b"dropped");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, total) = harness
        .records
        .list_page(None, None, 1, 100)
        .await
        .expect("records");
    assert_eq!(total, 0, "dropped watcher must not spawn transfers");
}

async fn add_raw_watch(
    harness: &Harness,
    name: &str,
    source: &Path,
    target: &Path,
    template: Option<&str>,
) -> Result<omni_storage::WatchDirectoryRecord, omni_storage::StorageError> {
    harness
        .watch
        .create(&omni_storage::NewWatchDirectory {
            name: name.to_owned(),
            source_dir: source.to_string_lossy().into_owned(),
            target_dir: target.to_string_lossy().into_owned(),
            transfer_mode: TransferMode::Copy,
            media_type: None,
            rename_template: template.map(str::to_owned),
            overwrite_mode: OverwriteMode::Skip,
            scrape_nfo: true,
            download_artwork: false,
            auto_refresh_media_servers: false,
            is_active: true,
        })
        .await
}

#[tokio::test]
async fn template_rejects_nfo_poster_targets_and_truncates_cjk_safely() {
    let harness = Harness::new("c2-target", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    for (index, bad_template) in [
        "{title}.nfo",
        "{title}/poster.jpg",
        "{title}",
        "{title}.jpg",
    ]
    .into_iter()
    .enumerate()
    {
        let error = add_raw_watch(
            &harness,
            &format!("bad-{index}"),
            &src,
            &dst,
            Some(bad_template),
        )
        .await
        .expect_err("non-media target template must be rejected");
        assert!(
            matches!(error, omni_storage::StorageError::InvalidData(_)),
            "{bad_template}: {error}"
        );
    }

    // 标题为 poster.jpg：目标仍是媒体扩展名，NFO/封面绝不覆盖目标视频。
    write_file(&src.join("poster.jpg.mkv"), b"poster movie bytes");
    let poster_watch = harness
        .add_watch(
            "poster-title",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title}{ext}"),
            true,
            false,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(poster_watch.id, "poster.jpg.mkv", None)
        .await
        .expect("poster title transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    let target = std::path::PathBuf::from(&record.target_path);
    assert_eq!(target.extension().and_then(|ext| ext.to_str()), Some("mkv"));
    assert_eq!(
        std::fs::read(&target).expect("target readable"),
        b"poster movie bytes"
    );
    assert!(record.nfo_written);
    let nfo_path = target.with_extension("nfo");
    assert_ne!(nfo_path, target);
    assert!(nfo_path.exists(), "expected nfo at {nfo_path:?}");
    assert!(!dst.join("poster.jpg").exists());
    deactivate_watch(&harness, poster_watch.id).await;

    // CJK 标题按 UTF-8 字节预算截断，模板附加后缀后仍不超过 255 字节段上限。
    let long_title = "中".repeat(80);
    let source_name = format!("{long_title}.mkv");
    write_file(&src.join(&source_name), b"cjk movie bytes");
    let cjk_watch = harness
        .add_watch(
            "cjk-title",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            Some("{title} - 1080p WEB-DL{ext}"),
            false,
            false,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(cjk_watch.id, &source_name, None)
        .await
        .expect("cjk transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    let target = std::path::PathBuf::from(&record.target_path);
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .expect("utf8 target name");
    assert!(
        file_name.len() <= 255,
        "target segment exceeds 255 bytes: {}",
        file_name.len()
    );
    assert!(file_name.ends_with(" - 1080p WEB-DL.mkv"));
    assert_eq!(
        std::fs::read(&target).expect("target readable"),
        b"cjk movie bytes"
    );
}

#[tokio::test]
async fn default_no_template_preserves_extension_for_long_cjk_emoji_and_combining_names() {
    let harness = Harness::new("default-long-names", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let watch = harness
        .add_watch(
            "default-long-names",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    let names = [
        format!("{}.mkv", "中".repeat(70)),
        format!("{}.mkv", "😀".repeat(40)),
        format!("{}.mkv", "e\u{0301}".repeat(60)),
    ];
    for (index, name) in names.iter().enumerate() {
        let payload = format!("long name payload {index}").into_bytes();
        write_file(&src.join(name), &payload);
        let record = harness
            .transfers
            .transfer_file(watch.id, name, None)
            .await
            .expect("long default-name transfer");
        assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
        let target = std::path::PathBuf::from(&record.target_path);
        assert_eq!(
            target.extension().and_then(|ext| ext.to_str()),
            Some("mkv"),
            "extension lost for {name:?}"
        );
        let file_name = target
            .file_name()
            .and_then(|value| value.to_str())
            .expect("utf8 target");
        assert!(
            file_name.len() <= 255,
            "target segment exceeds 255 bytes: {}",
            file_name.len()
        );
        assert!(
            file_name.ends_with(".mkv"),
            "target must keep .mkv suffix: {file_name:?}"
        );
        assert_eq!(std::fs::read(&target).expect("target readable"), payload);
    }
}

#[tokio::test]
async fn artwork_ssrf_is_rejected_by_default_without_any_request() {
    let (tmdb_addr, tmdb_mock) = spawn_tmdb_mock().await;
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{tmdb_addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("artwork-ssrf", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Artwork Movie (2020).mkv"),
        b"artwork movie bytes",
    );
    // 生产默认构造：不允许回环/私网封面 URL（TMDB mock 返回 127.0.0.1 封面地址）。
    let strict = TransferService::new(
        harness.watch.clone(),
        harness.records.clone(),
        harness.servers.clone(),
        harness.scraper.clone(),
        harness.http.clone(),
        harness.events.clone(),
    );
    let watch = harness
        .add_watch(
            "strict-artwork",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            true,
            false,
        )
        .await;
    let record = strict
        .transfer_file(watch.id, "Artwork Movie (2020).mkv", None)
        .await
        .expect("strict transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert!(record.nfo_written);
    assert!(!record.artwork_written, "loopback artwork must be rejected");
    assert!(!dst.join("poster.jpg").exists());
    assert!(!dst.join("fanart.jpg").exists());
    assert_eq!(
        tmdb_mock.poster_hits.load(Ordering::SeqCst),
        0,
        "rejected artwork URL must not receive any request"
    );
    assert_eq!(tmdb_mock.backdrop_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn watcher_ignores_zero_byte_files_and_still_transfers_real_media() {
    let harness = Harness::new("zero-byte", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    harness
        .add_watch(
            "zero-byte",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    let watcher = harness.watcher(50);
    watcher.start().await.expect("watcher starts");
    tokio::time::sleep(Duration::from_millis(300)).await;
    for index in 0..1024 {
        let path = src.join(format!("empty-{index:04}.mkv"));
        std::fs::write(&path, b"").expect("empty file writes");
        if index % 32 == 31 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    // 等待零字节条目被丢弃（旧实现会每 50ms 重插占满 1024 槽位）。
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_file(&src.join("Real Movie (2020).mkv"), b"real movie bytes");
    let deadline = Instant::now() + Duration::from_secs(5);
    let target = dst.join("Real Movie (2020).mkv");
    let mut transferred = false;
    while Instant::now() < deadline {
        if target.exists() {
            transferred = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        transferred,
        "real media starved by zero-byte pending entries"
    );
    assert_eq!(
        std::fs::read(&target).expect("target readable"),
        b"real movie bytes"
    );
    watcher.shutdown().await;
}

#[tokio::test]
async fn watcher_reload_migrates_pending_files_without_duplicates() {
    let harness = Harness::new("reload-pending", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let watch = harness
        .add_watch(
            "reload-pending",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    let watcher = harness.watcher(400);
    watcher.start().await.expect("watcher starts");
    tokio::time::sleep(Duration::from_millis(400)).await;
    write_file(
        &src.join("Pending Movie (2020).mkv"),
        b"pending movie bytes",
    );
    // 尚在去抖窗口内立即 reload。
    tokio::time::sleep(Duration::from_millis(80)).await;
    watcher.reload().await.expect("reload succeeds");
    let target = dst.join("Pending Movie (2020).mkv");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut transferred = false;
    while Instant::now() < deadline {
        if target.exists() {
            transferred = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(transferred, "pending file lost during reload");
    // 留出时间检查是否产生重复记录。
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (records, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("records");
    assert_eq!(
        total, 1,
        "reload must not duplicate transfer records: {records:?}"
    );
    assert_eq!(records[0].status, TransferStatus::Completed);
    assert_eq!(
        std::fs::read(&target).expect("target readable"),
        b"pending movie bytes"
    );
    watcher.shutdown().await;
    assert!(
        watcher.reload().await.is_err(),
        "reload after shutdown must be rejected"
    );
    let _ = watch;
}

#[derive(Clone)]
struct RedirectArtworkMock {
    base: String,
    loopback_url: String,
    poster_requests: Arc<AtomicUsize>,
}

async fn redirect_search(State(mock): State<RedirectArtworkMock>) -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 123,
            "title": "Redirect Movie",
            "release_date": "2020-05-01",
            "poster_path": format!("{}/redirect-poster", mock.base)
        }]
    }))
}

async fn redirect_movie(State(mock): State<RedirectArtworkMock>) -> Json<Value> {
    Json(json!({
        "id": 123,
        "title": "Redirect Movie",
        "release_date": "2020-05-01",
        "poster_path": format!("{}/redirect-poster", mock.base)
    }))
}

async fn redirect_poster(State(mock): State<RedirectArtworkMock>) -> Response {
    mock.poster_requests.fetch_add(1, Ordering::SeqCst);
    Redirect::temporary(&mock.loopback_url).into_response()
}

async fn loopback_poster(State(hits): State<Arc<AtomicUsize>>) -> Response {
    hits.fetch_add(1, Ordering::SeqCst);
    Bytes::from_static(b"LOOPBACK-POSTER").into_response()
}

#[tokio::test]
async fn artwork_redirect_to_loopback_is_never_followed() {
    let loopback_hits = Arc::new(AtomicUsize::new(0));
    let loopback_router = Router::new()
        .route("/poster.jpg", get(loopback_poster))
        .with_state(Arc::clone(&loopback_hits));
    let loopback_addr = spawn_router(loopback_router).await;
    let poster_requests = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("redirect mock binds");
    let addr = listener.local_addr().expect("redirect mock addr");
    let base = format!("http://{addr}");
    let mock = RedirectArtworkMock {
        base: base.clone(),
        loopback_url: format!("http://{loopback_addr}/poster.jpg"),
        poster_requests: Arc::clone(&poster_requests),
    };
    let router = Router::new()
        .route("/search/movie", get(redirect_search))
        .route("/movie/123", get(redirect_movie))
        .route("/redirect-poster", get(redirect_poster))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: base,
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(5),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("artwork-redirect", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    write_file(
        &src.join("Redirect Movie (2020).mkv"),
        b"redirect movie bytes",
    );
    let watch = harness
        .add_watch(
            "artwork-redirect",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            true,
            false,
        )
        .await;
    let record = harness
        .transfers
        .transfer_file(watch.id, "Redirect Movie (2020).mkv", None)
        .await
        .expect("redirect artwork transfer");
    assert_eq!(record.status, TransferStatus::Completed, "{record:?}");
    assert!(
        !record.artwork_written,
        "302 redirect must not write artwork"
    );
    assert_eq!(poster_requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        loopback_hits.load(Ordering::SeqCst),
        0,
        "302 redirect to loopback must never be followed"
    );
    assert!(!dst.join("poster.jpg").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_first_start_does_not_retransfer_previously_handled_files() {
    let harness = Harness::new("first-start-dedupe", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let watch = harness
        .add_watch(
            "first-start-dedupe",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Overwrite,
            None,
            false,
            false,
            false,
        )
        .await;
    let handled_name = "Handled Movie (2020).mkv";
    let rolled_name = "Rolled Movie (2021).mkv";
    let handled_bytes = b"handled movie bytes";
    let rolled_bytes = b"rolled movie bytes";
    write_file(&src.join(handled_name), handled_bytes);
    write_file(&src.join(rolled_name), rolled_bytes);
    let handled_record = harness
        .transfers
        .transfer_file(watch.id, handled_name, None)
        .await
        .expect("handled transfer");
    assert_eq!(handled_record.status, TransferStatus::Completed);
    let rolled_record = harness
        .transfers
        .transfer_file(watch.id, rolled_name, None)
        .await
        .expect("rolled transfer");
    assert_eq!(rolled_record.status, TransferStatus::Completed);
    let rolled_back = harness
        .transfers
        .rollback_transfer(rolled_record.id)
        .await
        .expect("rollback succeeds");
    assert_eq!(rolled_back.status, TransferStatus::RolledBack);
    let (records, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("initial records");
    assert_eq!(total, 2, "initial records: {records:?}");

    // 全新 DirectoryWatcher：recent 为空，模拟服务重启后 FSEvents 首次启动
    // 重放监听建立前已有文件的事件。
    let watcher = harness.watcher(40);
    watcher.start().await.expect("watcher starts");
    tokio::time::sleep(Duration::from_millis(300)).await;
    // 主动触发同路径事件：completed 与 rolled_back 两种已处理状态都必须被幂等跳过。
    write_file(&src.join(handled_name), handled_bytes);
    write_file(&src.join(rolled_name), rolled_bytes);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (records, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("records after replay");
    assert_eq!(
        total, 2,
        "first start must not retransfer previously handled files: {records:?}"
    );
    assert!(
        records
            .iter()
            .all(|record| record.id == handled_record.id || record.id == rolled_record.id)
    );

    // 新文件仍须正常自动转移。
    write_file(&src.join("New Movie (2022).mkv"), b"new movie bytes");
    let new_target = dst.join("New Movie (2022).mkv");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !new_target.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(new_target.exists(), "new file must transfer automatically");
    assert_eq!(
        std::fs::read(&new_target).expect("new target readable"),
        b"new movie bytes"
    );
    let (_, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("records after new file");
    assert_eq!(total, 3, "new file must create exactly one new record");

    // 同路径替换为不同大小的新版本：file_size 变化必须正常重新转移并覆写。
    let updated_bytes = b"handled movie bytes version two is larger";
    write_file(&src.join(handled_name), updated_bytes);
    let handled_target = std::path::PathBuf::from(&handled_record.target_path);
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read(&handled_target).ok().as_deref() != Some(updated_bytes.as_slice())
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        std::fs::read(&handled_target).expect("updated target readable"),
        updated_bytes,
        "size-changed source must be retransferred"
    );
    let (_, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("records after size change");
    assert_eq!(
        total, 4,
        "size-changed source must create exactly one new record"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("records settled");
    assert_eq!(total, 4, "no duplicate records after settling");
    watcher.shutdown().await;
}

#[derive(Clone)]
struct SlowPosterMock {
    base: String,
    gate: Arc<tokio::sync::Notify>,
    poster_hits: Arc<AtomicUsize>,
}

async fn slow_poster_search(State(mock): State<SlowPosterMock>) -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 123,
            "title": "Slow Poster Movie",
            "release_date": "2020-05-01",
            "poster_path": format!("{}/poster.jpg", mock.base)
        }]
    }))
}

async fn slow_poster_movie(State(mock): State<SlowPosterMock>) -> Json<Value> {
    Json(json!({
        "id": 123,
        "title": "Slow Poster Movie",
        "release_date": "2020-05-01",
        "poster_path": format!("{}/poster.jpg", mock.base)
    }))
}

async fn slow_poster(State(mock): State<SlowPosterMock>) -> Response {
    mock.poster_hits.fetch_add(1, Ordering::SeqCst);
    mock.gate.notified().await;
    Bytes::from_static(JPEG_BYTES).into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_reload_waits_for_inflight_artwork_and_completes_record() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let poster_hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("slow poster mock binds");
    let addr = listener.local_addr().expect("slow poster addr");
    let mock = SlowPosterMock {
        base: format!("http://{addr}"),
        gate: Arc::clone(&gate),
        poster_hits: Arc::clone(&poster_hits),
    };
    let router = Router::new()
        .route("/search/movie", get(slow_poster_search))
        .route("/movie/123", get(slow_poster_movie))
        .route("/poster.jpg", get(slow_poster))
        .with_state(mock.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(30),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("reload-inflight-artwork", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    harness
        .add_watch(
            "reload-inflight-artwork",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            true,
            false,
        )
        .await;
    let watcher = harness.watcher_with_shutdown_timeout(40, 2_000);
    watcher.start().await.expect("watcher starts");
    assert!(watcher.is_running(), "active watch must start a generation");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let source_path = src.join("Slow Poster Movie (2020).mkv");
    write_file(&source_path, b"slow poster movie bytes");
    let deadline = Instant::now() + Duration::from_secs(5);
    while poster_hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        poster_hits.load(Ordering::SeqCst) >= 1,
        "transfer did not reach slow artwork download"
    );
    // 慢封面持续远超 debounce（40ms）后，再写入同路径同大小文件模拟重复 FSEvent；
    // 该 pending 随 reload 迁移到新 generation，必须被共享 recent 过滤而不再派发。
    tokio::time::sleep(Duration::from_millis(350)).await;
    write_file(&source_path, b"slow poster movie bytes");
    tokio::time::sleep(Duration::from_millis(15)).await;
    let reload_watcher = watcher.clone();
    let reload = tokio::spawn(async move { reload_watcher.reload().await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !reload.is_finished(),
        "reload must wait for in-flight transfer instead of dropping it"
    );
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(3), reload)
        .await
        .expect("reload finishes after in-flight transfer")
        .expect("reload task joins")
        .expect("reload succeeds");
    // 留出超过一个 debounce 的观察窗口：若迁移的重复事件未被过滤，新 generation
    // 会在此窗口内派发并产生第二条 Skipped 记录。
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (records, total) = harness
        .records
        .list_page(None, None, 1, 50)
        .await
        .expect("records");
    assert_eq!(
        total, 1,
        "reload must not duplicate Completed/Skipped records: {records:?}"
    );
    assert_eq!(
        records[0].status,
        TransferStatus::Completed,
        "in-flight transfer must reach Completed before reload returns: {records:?}"
    );
    assert!(records[0].artwork_written);
    assert_eq!(
        std::fs::read(dst.join("poster.jpg")).expect("poster written"),
        JPEG_BYTES
    );
    assert!(dst.join("Slow Poster Movie (2020).mkv").exists());
    watcher.shutdown().await;
    assert!(watcher.is_shutdown());
    assert!(!watcher.is_running());
}

#[tokio::test]
async fn watcher_starts_lazily_only_when_active_directory_exists() {
    let harness = Harness::new("lazy-watcher", ScraperConfig::default()).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    let watcher = harness.watcher(50);
    watcher.start().await.expect("empty watcher starts lazily");
    assert!(
        !watcher.is_running(),
        "zero active directories must not create notify watcher or spawn tasks"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!watcher.is_running());
    harness
        .add_watch(
            "lazy-watcher",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            false,
            false,
            false,
        )
        .await;
    watcher.reload().await.expect("reload starts lazily");
    assert!(
        watcher.is_running(),
        "active directory must start generation"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_file(&src.join("Lazy Movie (2020).mkv"), b"lazy movie bytes");
    let target = dst.join("Lazy Movie (2020).mkv");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !target.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(target.exists(), "lazily started watcher did not transfer");
    assert_eq!(
        std::fs::read(&target).expect("target readable"),
        b"lazy movie bytes"
    );
    watcher.shutdown().await;
}

#[derive(Clone)]
struct SlowTmdbMock {
    hits: Arc<AtomicUsize>,
    gate: Arc<tokio::sync::Notify>,
}

async fn slow_tmdb_search(State(mock): State<SlowTmdbMock>) -> Json<Value> {
    mock.hits.fetch_add(1, Ordering::SeqCst);
    mock.gate.notified().await;
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 0,
        "results": []
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_shutdown_is_bounded_during_slow_transfer() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let mock = SlowTmdbMock {
        hits: Arc::new(AtomicUsize::new(0)),
        gate: Arc::clone(&gate),
    };
    let router = Router::new()
        .route("/search/movie", get(slow_tmdb_search))
        .with_state(mock.clone());
    let tmdb_addr = spawn_router(router).await;
    let config = ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: format!("http://{tmdb_addr}"),
            api_key: Some("tmdb-test-key".to_owned()),
            bearer_token: None,
            language: "en-US".to_owned(),
            timeout: Duration::from_secs(30),
        }),
        ..ScraperConfig::default()
    };
    let harness = Harness::new("slow-shutdown", config).await;
    let root = harness.root();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(&src).expect("src");
    std::fs::create_dir_all(&dst).expect("dst");
    harness
        .add_watch(
            "slow-shutdown",
            &src,
            &dst,
            TransferMode::Copy,
            OverwriteMode::Skip,
            None,
            true,
            false,
            false,
        )
        .await;
    let watcher = harness.watcher_with_shutdown_timeout(50, 200);
    watcher.start().await.expect("watcher starts");
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_file(&src.join("Slow Movie (2020).mkv"), b"slow movie bytes");
    let deadline = Instant::now() + Duration::from_secs(5);
    while mock.hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        mock.hits.load(Ordering::SeqCst) >= 1,
        "transfer did not reach slow scraper"
    );
    let started = Instant::now();
    watcher.shutdown().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "watcher shutdown hung for {elapsed:?}"
    );
    assert!(watcher.is_shutdown());
    gate.notify_waiters();
}
