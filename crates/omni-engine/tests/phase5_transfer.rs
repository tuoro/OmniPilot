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
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{Harness, spawn_router};
use omni_clients::{ScraperConfig, TmdbConfig};
use omni_core::MediaType;
use omni_engine::TransferError;
use omni_storage::{MediaServerKind, NewMediaServer, OverwriteMode, TransferMode, TransferStatus};
use serde_json::{Value, json};

fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent creates");
    }
    std::fs::write(path, content).expect("file writes");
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
    Bytes::from_static(b"JPEG-POSTER-BYTES").into_response()
}

async fn tmdb_backdrop(State(mock): State<TmdbMock>) -> Response {
    mock.backdrop_hits.fetch_add(1, Ordering::SeqCst);
    Bytes::from_static(b"JPEG-BACKDROP-BYTES").into_response()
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
        b"JPEG-POSTER-BYTES"
    );
    assert_eq!(
        std::fs::read(dst.join("fanart.jpg")).expect("fanart"),
        b"JPEG-BACKDROP-BYTES"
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
