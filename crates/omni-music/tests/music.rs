#![allow(missing_docs)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omni_clients::HttpClient;
use omni_music::{
    MAX_AUDIO_FILE_BYTES, MAX_FILENAME_BYTES, MAX_TAG_WRITE_BYTES, MusicBrainzClient, MusicError,
    MusicService, MusicTagPatch, OrganizeMode, OrganizeRequest, TheAudioDbClient, scan_directory,
    validate_music_base_url, write_tags,
};
use omni_storage::{Database, MetadataCacheRepo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-music-test-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn write_wav(path: &Path) {
    let sample_rate: u32 = 8_000;
    let samples: u32 = 800;
    let data_len = samples * 2;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(44 + data_len as usize, 0);
    std::fs::write(path, bytes).expect("write wav");
}

async fn cache_repo(label: &str) -> (MetadataCacheRepo, TempDir) {
    let dir = TempDir::new(label);
    let db_path = dir.path.join("omnipilot.db");
    let db = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database");
    let repo = MetadataCacheRepo::new(db.pool().clone());
    (repo, dir)
}

fn service(cache: MetadataCacheRepo) -> MusicService {
    MusicService::new(
        HttpClient::new(4, 2).expect("http"),
        "http://127.0.0.1:1".to_owned(),
        "http://127.0.0.1:1".to_owned(),
        Some("test-key".to_owned()),
        cache,
    )
    .with_file_io_semaphore_for_tests(Arc::new(tokio::sync::Semaphore::new(2)))
}

#[tokio::test]
async fn wav_tags_round_trip_and_clear() {
    let dir = TempDir::new("wav-tags");
    let path = dir.path.join("sample.wav");
    write_wav(&path);
    let cache = cache_repo("wav-cache").await;
    let service = service(cache.0);

    let initial = service.read_tags(&path).await.expect("read tags");
    assert_eq!(initial.title, None);
    assert!(initial.duration_secs.is_some());
    assert!(initial.sample_rate_hz.is_some());

    let patch = MusicTagPatch {
        title: Some("晴天".to_owned()),
        artist: Some("周杰伦".to_owned()),
        album: Some("叶惠美".to_owned()),
        album_artist: Some("周杰伦".to_owned()),
        track: Some(3),
        disc: Some(1),
        year: Some(2003),
        genre: Some("Pop".to_owned()),
    };
    let written = service.write_tags(&path, &patch).await.expect("write tags");
    assert_eq!(written.title.as_deref(), Some("晴天"));
    assert_eq!(written.artist.as_deref(), Some("周杰伦"));
    assert_eq!(written.album.as_deref(), Some("叶惠美"));
    assert_eq!(written.album_artist.as_deref(), Some("周杰伦"));
    assert_eq!(written.track, Some(3));
    assert_eq!(written.disc, Some(1));
    assert_eq!(written.year, Some(2003));
    assert_eq!(written.genre.as_deref(), Some("Pop"));

    let cleared = service
        .write_tags(
            &path,
            &MusicTagPatch {
                title: Some(String::new()),
                year: Some(0),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect("clear tags");
    assert_eq!(cleared.title, None);
    assert_eq!(cleared.year, None);
    assert_eq!(cleared.artist.as_deref(), Some("周杰伦"));

    let bad = write_tags(
        &path,
        &MusicTagPatch {
            artist: Some("x".repeat(2_000)),
            ..MusicTagPatch::default()
        },
    )
    .await;
    assert!(matches!(bad, Err(MusicError::InvalidInput(_))));
}

#[tokio::test]
async fn scan_rejects_symlink_escape_and_traversal() {
    let dir = TempDir::new("scan");
    let root = dir.path.join("library");
    let outside = dir.path.join("outside");
    std::fs::create_dir_all(root.join("album")).expect("root");
    std::fs::create_dir_all(&outside).expect("outside");
    write_wav(&root.join("album").join("a.wav"));
    write_wav(&root.join("b.WAV"));
    std::fs::write(root.join("notes.txt"), "not audio").expect("txt");
    write_wav(&outside.join("escape.wav"));
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("escape.wav"), root.join("escape.wav"))
        .expect("symlink");

    let result = scan_directory(&root, 2000).await.expect("scan");
    assert_eq!(result.total_files, 2);
    assert!(!result.truncated);
    assert!(
        result
            .files
            .iter()
            .all(|file| !file.path.contains("escape"))
    );
    assert!(
        result
            .files
            .iter()
            .all(|file| Path::new(&file.path).starts_with(&result.root))
    );
    assert!(result.skipped >= 2);

    let limited = scan_directory(&root, 1).await.expect("limited scan");
    assert_eq!(limited.total_files, 1);
    assert!(limited.truncated);

    let traversal = root.join("..").join("outside");
    let error = scan_directory(&traversal, 10)
        .await
        .expect_err("traversal rejected");
    assert!(matches!(error, MusicError::InvalidPath(_)));
}

#[tokio::test]
async fn organize_enforces_overlap_and_safe_names() {
    let dir = TempDir::new("organize");
    let source_dir = dir.path.join("incoming");
    let target_dir = dir.path.join("organized");
    std::fs::create_dir_all(&source_dir).expect("source");
    let source = source_dir.join("song.wav");
    write_wav(&source);
    let cache = cache_repo("organize-cache").await;
    let service = service(cache.0);

    let overlap = OrganizeRequest {
        source: source.clone(),
        target_dir: source_dir.clone(),
        mode: OrganizeMode::Copy,
        filename: None,
    };
    let overlap_result = service.organize(&overlap).await;
    assert!(
        matches!(overlap_result, Err(MusicError::Conflict(_))),
        "{overlap_result:?}"
    );

    let long_name = format!("{}.wav", "晴天🎵".repeat(100));
    let request = OrganizeRequest {
        source: source.clone(),
        target_dir: target_dir.clone(),
        mode: OrganizeMode::Copy,
        filename: Some(long_name),
    };
    let result = service.organize(&request).await.expect("organize");
    let target_name = Path::new(&result.target)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("target name");
    assert!(target_name.ends_with(".wav"));
    assert!(target_name.len() <= MAX_FILENAME_BYTES);
    assert!(target_name.is_char_boundary(target_name.len()));
    assert!(Path::new(&result.target).exists());
    assert!(source.exists());

    let duplicate = service.organize(&request).await;
    assert!(matches!(duplicate, Err(MusicError::Conflict(_))));

    let reserved_source = source_dir.join("reserved.wav");
    write_wav(&reserved_source);
    let reserved = service
        .organize(&OrganizeRequest {
            source: reserved_source,
            target_dir: target_dir.clone(),
            mode: OrganizeMode::Move,
            filename: Some("CON.wav".to_owned()),
        })
        .await
        .expect("reserved name sanitized");
    let reserved_name = Path::new(&reserved.target)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("reserved target");
    assert!(reserved_name.starts_with("_CON"));

    let bad_extension = service
        .organize(&OrganizeRequest {
            source: source.clone(),
            target_dir: target_dir.clone(),
            mode: OrganizeMode::Copy,
            filename: Some("evil.sh".to_owned()),
        })
        .await;
    assert!(matches!(bad_extension, Err(MusicError::InvalidExtension)));

    let traversal_target = target_dir.join("..").join("escape");
    let traversal = service
        .organize(&OrganizeRequest {
            source: source.clone(),
            target_dir: traversal_target,
            mode: OrganizeMode::Copy,
            filename: Some("x.wav".to_owned()),
        })
        .await;
    assert!(matches!(traversal, Err(MusicError::InvalidPath(_))));
}

#[tokio::test]
async fn file_io_semaphore_full_returns_busy() {
    let dir = TempDir::new("busy");
    let path = dir.path.join("busy.wav");
    write_wav(&path);
    let cache = cache_repo("busy-cache").await;
    let service =
        service(cache.0).with_file_io_semaphore_for_tests(Arc::new(tokio::sync::Semaphore::new(2)));
    let semaphore = service.file_io_semaphore();
    let first = semaphore.clone().acquire_owned().await.expect("permit1");
    let second = semaphore.clone().acquire_owned().await.expect("permit2");
    let result = service.read_tags(&path).await;
    assert!(matches!(result, Err(MusicError::Busy)));

    // 封面排队等待：专辑墙一次请求许多张，不能因为并发上限就缺图。
    let covers: Vec<_> = (0..8)
        .map(|_| {
            let (service, path) = (service.clone(), path.clone());
            tokio::spawn(async move { service.read_cover(&path).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(covers.iter().all(|cover| !cover.is_finished()));

    drop(first);
    drop(second);
    for cover in covers {
        let result = cover.await.expect("cover task");
        assert!(!matches!(result, Err(MusicError::Busy)));
    }
    assert!(service.read_tags(&path).await.is_ok());
}

struct MockServer {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_mock(responses: Vec<(u16, String)>) -> MockServer {
    spawn_mock_with_delay(Duration::ZERO, responses).await
}

async fn spawn_mock_with_delay(delay: Duration, responses: Vec<(u16, String)>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("addr");
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_clone = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 2048];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(read) => {
                        buffer.extend_from_slice(&chunk[..read]);
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let request = String::from_utf8_lossy(&buffer).into_owned();
            requests_clone
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
            let (status, body) = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or_else(|| (404, "{}".to_owned()));
            tokio::time::sleep(delay).await;
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    MockServer {
        base: format!("http://{addr}"),
        requests,
        handle,
    }
}

#[tokio::test]
async fn musicbrainz_search_is_cached_throttled_and_uses_canonical_user_agent() {
    let body = r#"{"count":1,"recordings":[{"id":"11111111-1111-1111-1111-111111111111","title":"晴天","length":269000,"score":"100","artist-credit":[{"name":"周杰伦","joinphrase":""}],"releases":[{"id":"22222222-2222-2222-2222-222222222222","title":"叶惠美","date":"2003-07-31"}]}]}"#;
    let mock = spawn_mock(vec![(200, body.to_owned())]).await;
    let (cache, _dir) = cache_repo("mb-cache").await;
    let http = HttpClient::new(4, 2).expect("http");
    let client = MusicBrainzClient::new(http.clone(), mock.base.clone(), cache.clone())
        .with_min_interval(Duration::ZERO);
    let result = client
        .search_recordings("周杰伦 晴天", 10)
        .await
        .expect("search");
    assert_eq!(result.source, "musicbrainz");
    assert_eq!(result.total, 1);
    assert_eq!(result.items[0].mbid, "11111111-1111-1111-1111-111111111111");
    assert_eq!(result.items[0].artist.as_deref(), Some("周杰伦"));
    assert_eq!(result.items[0].album.as_deref(), Some("叶惠美"));
    assert_eq!(result.items[0].year, Some(2003));
    assert_eq!(result.items[0].duration_secs, Some(269));
    let first_requests = mock.requests.lock().expect("requests").len();
    assert_eq!(first_requests, 1);
    let captured = mock.requests.lock().expect("requests")[0].clone();
    assert!(
        captured
            .to_ascii_lowercase()
            .contains("user-agent: omnipilot/0.1 (+https://github.com/tuoro/omnipilot)")
    );
    assert!(captured.contains("fmt=json"));
    assert!(captured.contains("recording/"));

    let cached = client
        .search_recordings("周杰伦 晴天", 10)
        .await
        .expect("cached");
    assert_eq!(cached.items.len(), 1);
    assert_eq!(mock.requests.lock().expect("requests").len(), 1);

    let second_client = MusicBrainzClient::new(http.clone(), mock.base.clone(), cache.clone())
        .with_min_interval(Duration::ZERO);
    let l2 = second_client
        .search_recordings("周杰伦 晴天", 10)
        .await
        .expect("l2 cached");
    assert_eq!(l2.items.len(), 1);
    assert_eq!(mock.requests.lock().expect("requests").len(), 1);

    // 不同 base URL 不能复用同一缓存键。
    let other_mock = spawn_mock(vec![(200, body.to_owned())]).await;
    let other_client = MusicBrainzClient::new(http, other_mock.base.clone(), cache)
        .with_min_interval(Duration::ZERO);
    let _ = other_client
        .search_recordings("周杰伦 晴天", 10)
        .await
        .expect("other base");
    assert_eq!(other_mock.requests.lock().expect("requests").len(), 1);
}

#[tokio::test]
async fn musicbrainz_default_throttle_waits_at_least_one_second() {
    let body = r#"{"count":0,"recordings":[]}"#;
    let mock = spawn_mock(vec![(200, body.to_owned()), (200, body.to_owned())]).await;
    let (cache, _dir) = cache_repo("mb-throttle").await;
    let client = MusicBrainzClient::new(
        HttpClient::new(4, 2).expect("http"),
        mock.base.clone(),
        cache,
    );
    let started = std::time::Instant::now();
    client.search_recordings("one", 1).await.expect("first");
    client.search_recordings("two", 1).await.expect("second");
    assert!(started.elapsed() >= Duration::from_millis(950));
    assert_eq!(mock.requests.lock().expect("requests").len(), 2);
}

#[tokio::test]
async fn theaudiodb_isolates_cache_by_key_and_redacts_errors() {
    let ok_body = r#"{"artists":[{"idArtist":"1","strArtist":"周杰伦","strCountry":"TW","strGenre":"Pop","strBiographyEN":"Jay"}]}"#;
    let mock = spawn_mock(vec![(200, ok_body.to_owned()), (200, ok_body.to_owned())]).await;
    let (cache, _dir) = cache_repo("audiodb-cache").await;
    let http = HttpClient::new(4, 2).expect("http");
    let client = TheAudioDbClient::new(
        http.clone(),
        mock.base.clone(),
        Some("super-secret-key".to_owned()),
        cache.clone(),
    );
    let artists = client.search_artist("周杰伦").await.expect("artists");
    assert_eq!(artists[0].name, "周杰伦");
    let requests = mock.requests.lock().expect("requests").len();
    assert_eq!(requests, 1);
    let captured = mock.requests.lock().expect("requests")[0].clone();
    assert!(captured.contains("super-secret-key"));
    assert_ne!(client.credential_fingerprint(), "super-secret-key");

    let other_key = TheAudioDbClient::new(
        http.clone(),
        mock.base.clone(),
        Some("other-key".to_owned()),
        cache.clone(),
    );
    let _ = other_key.search_artist("周杰伦").await.expect("other key");
    assert_eq!(mock.requests.lock().expect("requests").len(), 2);
}

#[tokio::test]
async fn theaudiodb_error_redacts_api_key() {
    let mock = spawn_mock(vec![(
        500,
        "upstream failed with super-secret-key in body".to_owned(),
    )])
    .await;
    let (cache, _dir) = cache_repo("audiodb-error").await;
    let client = TheAudioDbClient::new(
        HttpClient::new(4, 2).expect("http"),
        mock.base.clone(),
        Some("super-secret-key".to_owned()),
        cache,
    );
    let error = client
        .search_artist("anything")
        .await
        .expect_err("upstream error");
    let message = error.to_string();
    assert!(!message.contains("super-secret-key"));
    assert!(message.contains("HTTP 500"));
}

#[tokio::test]
async fn scan_skips_oversized_sparse_files_and_caps_directory_count() {
    let dir = TempDir::new("scan-limits");
    let huge = dir.path.join("huge.wav");
    let file = std::fs::File::create(&huge).expect("create sparse");
    file.set_len(MAX_AUDIO_FILE_BYTES + 1).expect("sparse len");
    let (cache, _cache_dir) = cache_repo("scan-limits-cache").await;
    let service = service(cache);
    let result = service.scan(&dir.path, 10).await.expect("scan huge");
    assert!(result.files.is_empty());
    assert!(result.skipped >= 1);
    assert_eq_tag_budget(&result);

    let root = TempDir::new("scan-dirs");
    for index in 0..520 {
        std::fs::create_dir_all(root.path.join(format!("d{index:03}"))).expect("dir");
    }
    let result = service.scan(&root.path, 10).await.expect("scan dirs");
    assert!(result.truncated, "directory budget must truncate scan");
    assert_eq!(result.files.len(), 0);
}

fn assert_eq_tag_budget(result: &omni_music::ScanResult) {
    assert!(result.tag_text_bytes <= 2 * 1024 * 1024);
}

#[tokio::test]
async fn tag_write_rejects_limits_and_failures_without_damaging_original_or_leaving_temps() {
    let dir = TempDir::new("tag-safe");
    let (cache, _cache_dir) = cache_repo("tag-safe-cache").await;
    let service = service(cache);
    let valid = dir.path.join("valid.wav");
    write_wav(&valid);
    let original = std::fs::read(&valid).expect("read wav");
    let too_long = "x".repeat(513);
    let error = service
        .write_tags(
            &valid,
            &MusicTagPatch {
                title: Some(too_long),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect_err("overlong tag rejected");
    assert!(matches!(error, MusicError::InvalidInput(_)));
    assert_eq!(std::fs::read(&valid).expect("read wav"), original);
    assert!(!has_temp_files(&dir.path));

    let bad = dir.path.join("bad.wav");
    std::fs::write(&bad, b"definitely not a wav").expect("write bad");
    let bad_bytes = std::fs::read(&bad).expect("read bad");
    let error = service
        .write_tags(
            &bad,
            &MusicTagPatch {
                title: Some("safe".to_owned()),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect_err("invalid audio rejected");
    assert!(matches!(error, MusicError::Tag(_)));
    assert_eq!(std::fs::read(&bad).expect("read bad"), bad_bytes);
    assert!(
        !has_temp_files(&dir.path),
        "failed tag write must clean temp file"
    );

    let oversized = dir.path.join("oversized.wav");
    let file = std::fs::File::create(&oversized).expect("create oversized");
    file.set_len(MAX_TAG_WRITE_BYTES + 1)
        .expect("oversized len");
    let error = service
        .write_tags(
            &oversized,
            &MusicTagPatch {
                title: Some("safe".to_owned()),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect_err("oversized write rejected");
    assert!(matches!(error, MusicError::InvalidInput(_)));
    assert!(!has_temp_files(&dir.path));
}

fn has_temp_files(path: &Path) -> bool {
    std::fs::read_dir(path)
        .expect("read dir")
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".omnipilot-tag-")
        })
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_are_rejected_and_move_never_overwrites_or_accepts_reserved_names() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("symlink-safety");
    let outside = dir.path.join("outside.wav");
    write_wav(&outside);
    let outside_bytes = std::fs::read(&outside).expect("outside bytes");
    let incoming = dir.path.join("incoming");
    let target_dir = dir.path.join("organized");
    std::fs::create_dir_all(&incoming).expect("incoming");
    std::fs::create_dir_all(&target_dir).expect("organized");
    let link = incoming.join("link.wav");
    symlink(&outside, &link).expect("symlink");
    let (cache, _cache_dir) = cache_repo("symlink-organize").await;
    let service = service(cache);

    let error = omni_music::read_tags(&link)
        .await
        .expect_err("read symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    let error = service
        .write_tags(
            &link,
            &MusicTagPatch {
                title: Some("overwrite".to_owned()),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect_err("write symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    assert_eq!(
        std::fs::read(&outside).expect("outside bytes"),
        outside_bytes
    );

    let error = service
        .organize(&OrganizeRequest {
            source: link.clone(),
            target_dir: target_dir.clone(),
            mode: OrganizeMode::Copy,
            filename: None,
        })
        .await
        .expect_err("organize symlink source");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    assert_eq!(
        std::fs::read(&outside).expect("outside bytes"),
        outside_bytes
    );

    // Move 模式目标已存在时必须拒绝且不得覆盖原目标。
    let source = incoming.join("song.wav");
    write_wav(&source);
    let existing = target_dir.join("existing.wav");
    std::fs::write(&existing, b"keep-existing").expect("seed target");
    let error = service
        .organize(&OrganizeRequest {
            source: source.clone(),
            target_dir: target_dir.clone(),
            mode: OrganizeMode::Move,
            filename: Some("existing.wav".to_owned()),
        })
        .await
        .expect_err("move must not overwrite");
    assert!(matches!(error, MusicError::Conflict(_)));
    assert_eq!(
        std::fs::read(&existing).expect("existing"),
        b"keep-existing"
    );
    assert!(source.exists());

    // 保留名按第一个 `.` 前检查（CON.txt.wav），标签中的 `/` 被清洗。
    let reserved = service
        .organize(&OrganizeRequest {
            source: source.clone(),
            target_dir: target_dir.clone(),
            mode: OrganizeMode::Copy,
            filename: Some("CON.txt.wav".to_owned()),
        })
        .await
        .expect("reserved filename sanitized");
    let reserved_name = Path::new(&reserved.target)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("reserved target name");
    assert!(reserved_name.starts_with('_'), "{reserved_name}");

    service
        .write_tags(
            &source,
            &MusicTagPatch {
                artist: Some("AC/DC".to_owned()),
                title: Some("Back/In:Black".to_owned()),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect("tag slash");
    let organized = service
        .organize(&OrganizeRequest {
            source: source.clone(),
            target_dir: target_dir.clone(),
            mode: OrganizeMode::Copy,
            filename: None,
        })
        .await
        .expect("organize slash tags");
    let organized_name = Path::new(&organized.target)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("organized name");
    assert!(organized_name.contains("AC_DC"), "{organized_name}");
    assert!(!organized_name.contains('/'), "{organized_name}");
}

#[tokio::test]
async fn musicbrainz_single_flight_and_bounded_queue_cover_waiters_and_overload() {
    let body = r#"{"count":0,"recordings":[]}"#;
    let mock = spawn_mock_with_delay(
        Duration::from_millis(120),
        vec![(200, body.to_owned()), (200, body.to_owned())],
    )
    .await;
    let (cache, _dir) = cache_repo("mb-singleflight").await;
    let http = HttpClient::new(4, 2).expect("http");
    let client = MusicBrainzClient::new(http.clone(), mock.base.clone(), cache.clone())
        .with_min_interval(Duration::ZERO);
    let (first, second) = tokio::join!(
        client.search_recordings("same query", 10),
        client.search_recordings("same query", 10)
    );
    assert!(first.is_ok());
    assert!(second.is_ok());
    assert_eq!(mock.requests.lock().expect("requests").len(), 1);

    let overload_mock = spawn_mock_with_delay(
        Duration::from_millis(5),
        (0..12).map(|_| (200, body.to_owned())).collect(),
    )
    .await;
    let overload = MusicBrainzClient::new(http, overload_mock.base.clone(), cache)
        .with_min_interval(Duration::from_millis(50));
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..12 {
        let client = overload.clone();
        tasks.spawn(async move {
            client
                .search_recordings(&format!("unique-{index}"), 5)
                .await
        });
    }
    let mut rate_limited = 0_usize;
    let mut succeeded = 0_usize;
    while let Some(result) = tasks.join_next().await {
        match result.expect("join") {
            Ok(_) => succeeded += 1,
            Err(MusicError::RateLimited(_)) => rate_limited += 1,
            Err(other) => panic!("unexpected overload result: {other:?}"),
        }
    }
    assert!(
        rate_limited >= 3,
        "bounded queue must reject excess waiters: {rate_limited}"
    );
    assert!(succeeded >= 1);
    let requests = overload_mock.requests.lock().expect("requests").len();
    assert!(
        requests <= 9,
        "at most 8 waiters + 1 active request: {requests}"
    );
}

#[tokio::test]
async fn music_base_url_validation_key_encoding_and_hot_reconfigure() {
    for invalid in [
        "http://127.0.0.1:8080",
        "http://10.0.0.5/api",
        "http://[::1]/api",
        "http://localhost:3000",
        "file:///etc/passwd",
        "https://user:pass@example.com/api",
        "https://example.com/api?x=1",
    ] {
        assert!(
            validate_music_base_url(invalid, false).is_err(),
            "must reject {invalid}"
        );
    }
    assert!(validate_music_base_url("http://127.0.0.1:8080", true).is_ok());
    assert!(validate_music_base_url("https://musicbrainz.org/ws/2", false).is_ok());

    let ad_mock = spawn_mock(vec![(200, r#"{"artists":[]}"#.to_owned())]).await;
    let (cache, _dir) = cache_repo("audiodb-key-encoding").await;
    let http = HttpClient::new(4, 2).expect("http");
    let client = TheAudioDbClient::new(
        http.clone(),
        ad_mock.base.clone(),
        Some("a/b?c#d".to_owned()),
        cache.clone(),
    );
    client.search_artist("encoded").await.expect("search");
    let captured = ad_mock.requests.lock().expect("requests")[0].clone();
    assert!(
        captured.contains("/a%2Fb%3Fc%23d/search.php"),
        "key must be a single percent-encoded path segment: {captured}"
    );

    let first = spawn_mock(vec![
        (200, r#"{"artists":[]}"#.to_owned()),
        (200, r#"{"artists":[]}"#.to_owned()),
        (200, r#"{"artists":[]}"#.to_owned()),
    ])
    .await;
    let second = spawn_mock(vec![
        (200, r#"{"artists":[]}"#.to_owned()),
        (200, r#"{"artists":[]}"#.to_owned()),
        (200, r#"{"artists":[]}"#.to_owned()),
    ])
    .await;
    let service = MusicService::new(
        http.clone(),
        "https://example.com/ws/2".to_owned(),
        first.base.clone(),
        Some("key-one".to_owned()),
        cache.clone(),
    )
    .with_allow_private_network_for_tests(true);
    service
        .search_audiodb_artist("one")
        .await
        .expect("first endpoint");
    assert_eq!(first.requests.lock().expect("requests").len(), 1);
    assert!(first.requests.lock().expect("requests")[0].contains("/key-one/search.php"));

    service
        .reconfigure(
            http.clone(),
            "https://example.com/ws/2".to_owned(),
            second.base.clone(),
            Some("key-two".to_owned()),
            cache.clone(),
        )
        .expect("reconfigure");
    service
        .search_audiodb_artist("two")
        .await
        .expect("second endpoint");
    assert_eq!(second.requests.lock().expect("requests").len(), 1);
    assert!(second.requests.lock().expect("requests")[0].contains("/key-two/search.php"));

    let error = service
        .reconfigure(
            http,
            "file:///etc/passwd".to_owned(),
            second.base.clone(),
            Some("bad".to_owned()),
            cache,
        )
        .expect_err("invalid base url rejected");
    assert!(matches!(error, MusicError::InvalidInput(_)));
    service
        .search_audiodb_artist("three")
        .await
        .expect("old endpoint remains active after rejected reconfigure");
    assert_eq!(second.requests.lock().expect("requests").len(), 2);

    // 两阶段 API：prepare 只做本地校验/构建（失败不改变运行态），install 原子成对替换。
    let clients = service
        .prepare_clients(
            "https://example.com/ws/2".to_owned(),
            first.base.clone(),
            Some("key-one".to_owned()),
        )
        .expect("valid candidate prepares without network");
    assert_eq!(first.requests.lock().expect("requests").len(), 1);
    service.install_clients(clients);
    service
        .search_audiodb_artist("four")
        .await
        .expect("installed endpoint works");
    assert_eq!(first.requests.lock().expect("requests").len(), 2);
    assert!(first.requests.lock().expect("requests")[1].contains("/key-one/search.php"));

    let rejected = service
        .prepare_clients(
            "file:///etc/passwd".to_owned(),
            second.base.clone(),
            Some("bad".to_owned()),
        )
        .expect_err("invalid candidate must fail during prepare");
    assert!(matches!(rejected, MusicError::InvalidInput(_)));
    service
        .search_audiodb_artist("five")
        .await
        .expect("old clients remain active after rejected prepare");
    assert_eq!(first.requests.lock().expect("requests").len(), 3);
    assert_eq!(second.requests.lock().expect("requests").len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn parent_symlink_chain_is_rejected_for_tags_and_organize() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("parent-symlink-chain");
    let outside = dir.path.join("outside");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let outside_source = outside.join("secret.wav");
    write_wav(&outside_source);
    let outside_source_bytes = std::fs::read(&outside_source).expect("outside source");
    let outside_target = outside.join("target.wav");
    write_wav(&outside_target);
    let outside_target_bytes = std::fs::read(&outside_target).expect("outside target");
    let parent_link = dir.path.join("parent-link");
    symlink(&outside, &parent_link).expect("parent symlink");

    let (cache, _cache_dir) = cache_repo("parent-symlink-chain").await;
    let service = service(cache);
    let linked_source = parent_link.join("secret.wav");

    let error = omni_music::read_tags(&linked_source)
        .await
        .expect_err("read through parent symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    let error = service
        .write_tags(
            &linked_source,
            &MusicTagPatch {
                title: Some("overwrite".to_owned()),
                ..MusicTagPatch::default()
            },
        )
        .await
        .expect_err("write through parent symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    assert_eq!(
        std::fs::read(&outside_source).expect("outside source unchanged"),
        outside_source_bytes
    );

    let normal_source = dir.path.join("normal.wav");
    write_wav(&normal_source);
    let normal_target_dir = dir.path.join("organized");
    std::fs::create_dir_all(&normal_target_dir).expect("organized");
    let error = service
        .organize(&OrganizeRequest {
            source: linked_source.clone(),
            target_dir: normal_target_dir.clone(),
            mode: OrganizeMode::Copy,
            filename: None,
        })
        .await
        .expect_err("organize source through parent symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    assert_eq!(
        std::fs::read(&outside_source).expect("outside source unchanged"),
        outside_source_bytes
    );

    let error = service
        .organize(&OrganizeRequest {
            source: normal_source.clone(),
            target_dir: parent_link.join("sub"),
            mode: OrganizeMode::Copy,
            filename: Some("escape.wav".to_owned()),
        })
        .await
        .expect_err("organize target through parent symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    assert!(!outside.join("sub").exists());
    assert_eq!(
        std::fs::read(&outside_target).expect("outside target unchanged"),
        outside_target_bytes
    );

    // 二级父目录 symlink 也必须拒绝（仅 /var、/tmp、/etc 根级别名放行）。
    let nested_parent = dir.path.join("nested");
    std::fs::create_dir_all(&nested_parent).expect("nested parent");
    let nested_link = nested_parent.join("link");
    symlink(&outside, &nested_link).expect("nested symlink");
    let error = service
        .organize(&OrganizeRequest {
            source: normal_source,
            target_dir: nested_link.join("sub"),
            mode: OrganizeMode::Copy,
            filename: Some("escape.wav".to_owned()),
        })
        .await
        .expect_err("organize target through nested symlink");
    assert!(matches!(error, MusicError::InvalidPath(_)));
    assert!(!outside.join("sub").exists());
}

#[tokio::test]
async fn read_cover_accepts_max_opus_cover_and_rejects_over_limit() {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile as _, TaggedFileExt as _};
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::probe::Probe;

    let dir = TempDir::new("cover-opus");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.opus");

    // 2 MiB 上限封面在 Vorbis comment 中会以约 2.67 MiB base64 存储，
    // 必须能在 3 MiB allocation limit / 4 MiB 总预算内读取成功；
    // 超过 2 MiB 的封面必须按业务上限拒绝。
    for (label, size, expected_ok) in [
        ("max", omni_music::MAX_COVER_BYTES, true),
        ("over", omni_music::MAX_COVER_BYTES + 1, false),
    ] {
        let path = dir.path.join(format!("cover-{label}.opus"));
        std::fs::copy(&fixture, &path).expect("copy opus fixture");

        let mut image = vec![0xFF, 0xD8, 0xFF, 0xE0];
        image.resize(size, 0x42);
        let mut tagged = Probe::open(&path)
            .expect("open opus")
            .guess_file_type()
            .expect("guess opus")
            .read()
            .expect("read opus");
        let tag = tagged.primary_tag_mut().expect("opus vorbis comments");
        tag.push_picture(
            Picture::unchecked(image.clone())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
        );
        tagged
            .save_to_path(&path, WriteOptions::default())
            .expect("save opus cover");

        let result = omni_music::read_cover(&path).await;
        if expected_ok {
            let cover = result.unwrap_or_else(|error| panic!("read {label} cover: {error}"));
            assert_eq!(cover.mime, "image/jpeg");
            assert_eq!(cover.bytes, image);
        } else {
            let error = result.expect_err("over-limit cover must be rejected");
            assert!(
                matches!(&error, MusicError::InvalidInput(message) if message.contains("exceeds")),
                "{error:?}"
            );
        }
    }
}

#[tokio::test]
async fn read_cover_rejects_multiple_large_covers_over_total_budget() {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile as _, TaggedFileExt as _};
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::probe::Probe;

    let dir = TempDir::new("cover-budget");
    let path = dir.path.join("multiple.opus");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiny.opus"),
        &path,
    )
    .expect("copy opus fixture");

    // 两张 2 MiB 封面：base64 后约 5.34 MiB，超过 3 MiB 单项上限与 4 MiB 总预算，必须明确拒绝。
    let mut image = vec![0xFF, 0xD8, 0xFF, 0xE0];
    image.resize(omni_music::MAX_COVER_BYTES, 0x42);
    let mut tagged = Probe::open(&path)
        .expect("open opus")
        .guess_file_type()
        .expect("guess opus")
        .read()
        .expect("read opus");
    let tag = tagged.primary_tag_mut().expect("opus vorbis comments");
    for _ in 0..2 {
        tag.push_picture(
            Picture::unchecked(image.clone())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
        );
    }
    tagged
        .save_to_path(&path, WriteOptions::default())
        .expect("save multiple opus covers");

    let error = omni_music::read_cover(&path)
        .await
        .expect_err("multiple oversized covers must be rejected");
    assert!(
        matches!(&error, MusicError::InvalidInput(message) if message.contains("exceeds")),
        "{error:?}"
    );
}
