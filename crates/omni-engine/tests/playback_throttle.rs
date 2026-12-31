//! PR C 四闭环播放智能限速引擎集成测试（本地 mock qBittorrent，无外网）。

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{HeaderMap, SET_COOKIE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{Harness, spawn_router};
use omni_clients::ScraperConfig;
use omni_core::PlaybackSessionTracker;
use omni_engine::{PlaybackThrottleService, is_lan_ip};
use omni_storage::{
    DownloaderKind, NewDownloader, PlaybackThrottleConfigPatch, PlaybackThrottleRepo,
    ThrottleOriginalLimits,
};
use serde_json::{Value, json};

const HASH_DOWNLOADING: &str = "1111111111111111111111111111111111111111";
const HASH_SEEDING: &str = "2222222222222222222222222222222222222222";
const HASH_PAUSED: &str = "3333333333333333333333333333333333333333";

fn form_map(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

#[derive(Debug, Clone)]
struct QbTorrentState {
    hash: String,
    state: String,
}

#[derive(Debug)]
struct QbState {
    limit_utp_rate: bool,
    limit_tcp_overhead: bool,
    up_rate_limit: u64,
    dl_rate_limit: u64,
    up_info_speed: u64,
    dl_info_speed: u64,
    reported_up_limit_override: Option<u64>,
    torrents: Vec<QbTorrentState>,
    requests: Vec<String>,
    pause_calls: Vec<Vec<String>>,
    resume_calls: Vec<Vec<String>>,
    set_upload_calls: Vec<u64>,
    set_download_calls: Vec<u64>,
    preference_mutations: usize,
}

#[derive(Clone)]
struct QbMock {
    inner: Arc<Mutex<QbState>>,
}

impl QbMock {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(QbState {
                limit_utp_rate: true,
                limit_tcp_overhead: true,
                up_rate_limit: 0,
                dl_rate_limit: 0,
                up_info_speed: 0,
                dl_info_speed: 0,
                reported_up_limit_override: None,
                torrents: Vec::new(),
                requests: Vec::new(),
                pause_calls: Vec::new(),
                resume_calls: Vec::new(),
                set_upload_calls: Vec::new(),
                set_download_calls: Vec::new(),
                preference_mutations: 0,
            })),
        }
    }

    fn set_torrents(&self, torrents: &[(&str, &str)]) {
        self.inner.lock().expect("qb lock").torrents = torrents
            .iter()
            .map(|(hash, state)| QbTorrentState {
                hash: (*hash).to_owned(),
                state: (*state).to_owned(),
            })
            .collect();
    }

    fn requests(&self) -> Vec<String> {
        self.inner.lock().expect("qb lock").requests.clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, QbState> {
        self.inner.lock().expect("qb lock")
    }
}

fn qb_torrent_json(torrent: &QbTorrentState) -> Value {
    json!({
        "hash": torrent.hash,
        "name": format!("torrent-{}", torrent.hash),
        "state": torrent.state,
        "progress": 0.25,
        "dlspeed": 1000,
        "upspeed": 200,
        "eta": 60,
        "size": 2048,
        "total_size": 2048,
        "save_path": "/downloads",
        "category": "",
        "tags": "",
        "ratio": 0.5,
        "num_seeds": 2,
        "num_leechs": 3,
        "added_on": 1_700_000_000,
        "completion_on": 0,
        "dl_limit": -1,
        "up_limit": -1
    })
}

async fn spawn_qb_mock(mock: QbMock) -> SocketAddr {
    let router = Router::new()
        .route("/api/v2/auth/login", post(qb_login))
        .route("/api/v2/app/preferences", get(qb_preferences))
        .route("/api/v2/transfer/info", get(qb_transfer_info))
        .route("/api/v2/transfer/setUploadLimit", post(qb_set_upload))
        .route("/api/v2/transfer/setDownloadLimit", post(qb_set_download))
        .route("/api/v2/torrents/info", get(qb_torrents_info))
        .route("/api/v2/torrents/pause", post(qb_pause))
        .route("/api/v2/torrents/stop", post(qb_pause))
        .route("/api/v2/torrents/resume", post(qb_resume))
        .route("/api/v2/torrents/start", post(qb_resume))
        .fallback(qb_fallback)
        .with_state(mock);
    spawn_router(router).await
}

async fn qb_login() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        HeaderValue::from_static("SID=mock-sid; HttpOnly; Path=/"),
    );
    (StatusCode::OK, headers, "Ok.").into_response()
}

async fn qb_preferences(State(mock): State<QbMock>) -> Response {
    let state = mock.state();
    let mut guard = state;
    guard
        .requests
        .push("GET /api/v2/app/preferences".to_owned());
    (
        StatusCode::OK,
        Json(json!({
            "limit_utp_rate": guard.limit_utp_rate,
            "limit_tcp_overhead": guard.limit_tcp_overhead,
            "dl_limit": guard.dl_rate_limit,
            "up_limit": guard.up_rate_limit,
            "alt_dl_limit": 102400,
            "alt_up_limit": 102400
        })),
    )
        .into_response()
}

async fn qb_transfer_info(State(mock): State<QbMock>) -> Response {
    let mut state = mock.state();
    state.requests.push("GET /api/v2/transfer/info".to_owned());
    let reported_limit = state
        .reported_up_limit_override
        .unwrap_or(state.up_rate_limit);
    (
        StatusCode::OK,
        Json(json!({
            "up_info_speed": state.up_info_speed,
            "dl_info_speed": state.dl_info_speed,
            "up_rate_limit": reported_limit,
            "dl_rate_limit": state.dl_rate_limit
        })),
    )
        .into_response()
}

async fn qb_set_upload(State(mock): State<QbMock>, body: Bytes) -> Response {
    let limit = form_map(&body)
        .get("limit")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    let mut state = mock.state();
    state
        .requests
        .push("POST /api/v2/transfer/setUploadLimit".to_owned());
    state.set_upload_calls.push(limit);
    if limit != u64::MAX {
        state.up_rate_limit = limit;
    }
    (StatusCode::OK, "").into_response()
}

async fn qb_set_download(State(mock): State<QbMock>, body: Bytes) -> Response {
    let limit = form_map(&body)
        .get("limit")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    let mut state = mock.state();
    state
        .requests
        .push("POST /api/v2/transfer/setDownloadLimit".to_owned());
    state.set_download_calls.push(limit);
    if limit != u64::MAX {
        state.dl_rate_limit = limit;
    }
    (StatusCode::OK, "").into_response()
}

async fn qb_torrents_info(State(mock): State<QbMock>) -> Response {
    let mut state = mock.state();
    state.requests.push("GET /api/v2/torrents/info".to_owned());
    let torrents: Vec<Value> = state.torrents.iter().map(qb_torrent_json).collect();
    (StatusCode::OK, Json(Value::Array(torrents))).into_response()
}

fn parse_hashes(body: &Bytes) -> Vec<String> {
    form_map(body)
        .get("hashes")
        .map(|raw| {
            raw.split('|')
                .map(str::trim)
                .filter(|hash| !hash.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

async fn qb_pause(State(mock): State<QbMock>, body: Bytes) -> Response {
    let hashes = parse_hashes(&body);
    let mut state = mock.state();
    state
        .requests
        .push("POST /api/v2/torrents/pause".to_owned());
    state.pause_calls.push(hashes.clone());
    for torrent in &mut state.torrents {
        if hashes.contains(&torrent.hash) {
            torrent.state = if torrent.state.contains("UP") {
                "pausedUP".to_owned()
            } else {
                "pausedDL".to_owned()
            };
        }
    }
    (StatusCode::OK, "").into_response()
}

async fn qb_resume(State(mock): State<QbMock>, body: Bytes) -> Response {
    let hashes = parse_hashes(&body);
    let mut state = mock.state();
    state
        .requests
        .push("POST /api/v2/torrents/resume".to_owned());
    state.resume_calls.push(hashes.clone());
    for torrent in &mut state.torrents {
        if hashes.contains(&torrent.hash) {
            torrent.state = if torrent.state.contains("UP") {
                "uploading".to_owned()
            } else {
                "downloading".to_owned()
            };
        }
    }
    (StatusCode::OK, "").into_response()
}

async fn qb_fallback(
    State(mock): State<QbMock>,
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> Response {
    mock.state()
        .requests
        .push(format!("{method} {}", uri.path()));
    (StatusCode::NOT_FOUND, "not found").into_response()
}

struct Fixture {
    harness: Harness,
    mock: QbMock,
    downloader_id: i64,
    tracker: PlaybackSessionTracker,
    service: PlaybackThrottleService,
}

async fn setup() -> Fixture {
    let harness = Harness::new("playback-throttle", ScraperConfig::default()).await;
    let mock = QbMock::new();
    let addr = spawn_qb_mock(mock.clone()).await;
    let downloader_id = harness
        .downloaders
        .create(&NewDownloader {
            name: "qb-mock".to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: format!("http://{addr}"),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: Some("/downloads".to_owned()),
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: true,
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("downloader creates")
        .id;
    let tracker = PlaybackSessionTracker::new();
    let service = PlaybackThrottleService::new(
        PlaybackThrottleRepo::new(harness.db.pool().clone()),
        harness.downloaders.clone(),
        harness.http.clone(),
        tracker.clone(),
    )
    .with_verification_delay(Duration::ZERO);
    Fixture {
        harness,
        mock,
        downloader_id,
        tracker,
        service,
    }
}

fn enabled_config(total_upload_kbps: i64, floor_kbps: i64) -> PlaybackThrottleConfigPatch {
    PlaybackThrottleConfigPatch {
        enabled: Some(true),
        total_upload_kbps: Some(total_upload_kbps),
        wan_safety_factor: Some(1.5),
        min_upload_floor_kbps: Some(floor_kbps),
        lan_pause_downloading: Some(false),
        cooldown_secs: Some(5),
        downloader_ids: Some(Vec::new()),
    }
}

#[tokio::test]
async fn disabled_by_default_playback_never_calls_downloader() {
    let fixture = setup().await;
    fixture.tracker.report(
        "wan-session",
        "8.8.8.8".parse().expect("ip"),
        Some(8_000_000),
    );
    fixture.tracker.report(
        "lan-session",
        "192.168.1.10".parse().expect("ip"),
        Some(5_000_000),
    );
    fixture.service.tick().await.expect("tick disabled");
    fixture.service.tick().await.expect("tick disabled again");
    assert!(
        fixture.mock.requests().is_empty(),
        "disabled throttle must not touch downloader: {:?}",
        fixture.mock.requests()
    );
    let status = fixture.service.status().await.expect("status");
    assert!(!status.config.enabled);
    assert_eq!(status.wan_sessions, 1);
    assert_eq!(status.lan_sessions, 1);
    assert_eq!(status.wan_total_bitrate_bps, 8_000_000);
}

#[tokio::test]
async fn preflight_reports_qb_bypass_risks_without_mutating_preferences() {
    let fixture = setup().await;
    {
        let mut state = fixture.mock.state();
        state.limit_utp_rate = false;
        state.limit_tcp_overhead = false;
    }
    let entries = fixture.service.preflight(None).await.expect("preflight");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert!(entry.ok);
    assert_eq!(entry.downloader_id, fixture.downloader_id);
    assert!(
        entry
            .bypass_risks
            .iter()
            .any(|r| r == "qb_utp_rate_not_limited")
    );
    assert!(
        entry
            .bypass_risks
            .iter()
            .any(|r| r == "qb_tcp_overhead_not_limited")
    );
    let status = fixture.service.status().await.expect("status");
    assert!(
        status
            .bypass_risks
            .iter()
            .any(|risk| risk == "qb_utp_rate_not_limited")
    );
    assert!(
        status
            .bypass_risks
            .iter()
            .any(|risk| risk == "qb_tcp_overhead_not_limited")
    );
    assert!(
        status.downloaders[0]
            .bypass_risks
            .iter()
            .any(|risk| risk == "qb_utp_rate_not_limited")
    );
    let state = fixture.mock.state();
    assert_eq!(state.preference_mutations, 0);
    assert!(state.requests.iter().all(
        |request| !request.contains("preferences") || request == "GET /api/v2/app/preferences"
    ));
    assert!(
        state
            .requests
            .iter()
            .all(|request| !request.contains("toggleSpeedLimitsMode"))
    );
}

#[tokio::test]
async fn wan_playback_applies_dynamic_upload_limit_floor_and_preserves_lower_original() {
    let fixture = setup().await;
    {
        let mut state = fixture.mock.state();
        state.dl_rate_limit = 2_000_000;
        state.up_rate_limit = 0;
    }
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    fixture
        .tracker
        .report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    fixture.service.tick().await.expect("tick");
    {
        let state = fixture.mock.state();
        // 8_000_000 bps / 8000 * 1.5 = 1500 KiB/s reserved；10000 - 1500 = 8500 KiB/s。
        assert_eq!(state.set_upload_calls.last().copied(), Some(8_704_000));
        assert_eq!(state.up_rate_limit, 8_704_000);
        assert_eq!(state.dl_rate_limit, 2_000_000, "download limit preserved");
        assert!(
            state.pause_calls.is_empty(),
            "WAN must never pause torrents"
        );
        assert!(state.resume_calls.is_empty());
        assert!(
            state
                .requests
                .iter()
                .all(|request| !request.contains("toggleSpeedLimitsMode"))
        );
    }
    let stored = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone())
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert!(stored.active);
    assert_eq!(stored.orig_up_limit_bytes, Some(0));
    assert_eq!(stored.orig_dl_limit_bytes, Some(2_000_000));
    assert_eq!(stored.applied_up_limit_bytes, Some(8_704_000));

    // 预留超过线路总带宽时落到 min_upload_floor_kbps。
    fixture
        .service
        .update_config(enabled_config(1_000, 256))
        .await
        .expect("floor config");
    fixture.service.tick().await.expect("tick floor");
    assert_eq!(
        fixture.mock.state().set_upload_calls.last().copied(),
        Some(256 * 1024)
    );
    assert_eq!(
        fixture.service.status().await.expect("status").downloaders[0].applied_upload_limit_bytes,
        Some(256 * 1024)
    );

    // 原始更低限速不得被提高。
    fixture.service.restore_all().await.expect("restore");
    let calls_after_restore = fixture.mock.state().set_upload_calls.len();
    fixture.mock.state().up_rate_limit = 100 * 1024;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("config again");
    fixture.service.tick().await.expect("tick lower original");
    assert_eq!(fixture.mock.state().up_rate_limit, 100 * 1024);
    let stored = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone())
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert_eq!(
        stored.applied_up_limit_bytes,
        Some(100 * 1024),
        "apply must keep original lower limit"
    );
    let state = fixture.mock.state();
    assert!(
        state.set_upload_calls[calls_after_restore..]
            .iter()
            .all(|limit| *limit == 100 * 1024),
        "must never raise above original lower limit: {:?}",
        &state.set_upload_calls[calls_after_restore..]
    );
}

#[tokio::test]
async fn lan_playback_pauses_only_downloading_torrents_and_restores_after_cooldown() {
    let fixture = setup().await;
    fixture.mock.set_torrents(&[
        (HASH_DOWNLOADING, "downloading"),
        (HASH_SEEDING, "uploading"),
        (HASH_PAUSED, "pausedDL"),
    ]);
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(true),
            total_upload_kbps: Some(0),
            wan_safety_factor: Some(1.5),
            min_upload_floor_kbps: Some(256),
            lan_pause_downloading: Some(true),
            cooldown_secs: Some(5),
            downloader_ids: Some(Vec::new()),
        })
        .await
        .expect("enable LAN pause");
    fixture
        .tracker
        .report("lan", "192.168.1.20".parse().expect("ip"), Some(5_000_000));
    fixture.service.tick().await.expect("tick LAN");
    {
        let state = fixture.mock.state();
        assert_eq!(state.pause_calls.len(), 1);
        assert_eq!(
            state.pause_calls[0],
            vec![HASH_DOWNLOADING.to_owned()],
            "only downloading torrent may be paused"
        );
        assert!(
            state
                .pause_calls
                .iter()
                .flatten()
                .all(|hash| hash != HASH_SEEDING && hash != HASH_PAUSED)
        );
        assert!(state.resume_calls.is_empty());
    }
    let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
    let stored = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert!(stored.active);
    assert_eq!(stored.paused_hashes, vec![HASH_DOWNLOADING.to_owned()]);

    // 播放结束后进入冷却期；期间新播放取消恢复。
    fixture.tracker.clear();
    fixture.service.tick().await.expect("tick cooldown start");
    assert!(fixture.mock.state().resume_calls.is_empty());
    let status = fixture.service.status().await.expect("status");
    assert!(status.restore_pending_secs.is_some());

    fixture.tracker.report(
        "lan-again",
        "192.168.1.21".parse().expect("ip"),
        Some(5_000_000),
    );
    fixture.service.tick().await.expect("tick playback resumes");
    assert!(
        fixture
            .service
            .status()
            .await
            .expect("status")
            .restore_pending_secs
            .is_none(),
        "new playback cancels pending restore"
    );
    assert!(fixture.mock.state().resume_calls.is_empty());

    // 再次结束并等待冷却（最小 5 秒）后精准恢复。
    fixture.tracker.clear();
    fixture.service.tick().await.expect("tick cooldown restart");
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    fixture.service.tick().await.expect("tick restore");
    {
        let state = fixture.mock.state();
        assert_eq!(state.resume_calls.len(), 1);
        assert_eq!(state.resume_calls[0], vec![HASH_DOWNLOADING.to_owned()]);
        assert!(
            state
                .resume_calls
                .iter()
                .flatten()
                .all(|hash| hash != HASH_SEEDING && hash != HASH_PAUSED)
        );
        assert_eq!(state.up_rate_limit, 0, "original unlimited upload restored");
    }
    let stored = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert!(!stored.active);
    assert!(stored.paused_hashes.is_empty());
}

#[tokio::test]
async fn disabling_config_immediately_restores_original_limits() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    fixture
        .tracker
        .report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().up_rate_limit, 8_704_000);
    let status = fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(false),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("disable");
    assert!(!status.config.enabled);
    assert_eq!(
        fixture.mock.state().up_rate_limit,
        0,
        "disabling must immediately restore original unlimited upload"
    );
    let stored = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone())
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert!(!stored.active);
    assert_eq!(stored.applied_up_limit_bytes, None);
    assert!(
        !fixture
            .mock
            .requests()
            .iter()
            .any(|request| request.contains("toggleSpeedLimitsMode")),
        "forbidden qB toggle endpoint must never be called"
    );
}

#[tokio::test]
async fn crash_recovery_restores_original_limits_and_only_our_paused_hashes() {
    let fixture = setup().await;
    let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
    let original = ThrottleOriginalLimits {
        download_limit_bytes: 1_000_000,
        download_limit_enabled: true,
        upload_limit_bytes: 500_000,
        upload_limit_enabled: true,
    };
    repo.begin_active(fixture.downloader_id, &original, 100)
        .await
        .expect("begin active");
    repo.update_applied(
        fixture.downloader_id,
        Some(300_000),
        &[HASH_DOWNLOADING.to_owned(), HASH_PAUSED.to_owned()],
        200,
    )
    .await
    .expect("update applied");
    {
        let mut state = fixture.mock.state();
        state.up_rate_limit = 300_000;
        state.dl_rate_limit = 1_000_000;
    }
    fixture.mock.set_torrents(&[
        (HASH_DOWNLOADING, "pausedDL"),
        (HASH_PAUSED, "pausedDL"),
        (HASH_SEEDING, "uploading"),
    ]);
    let restored = fixture
        .service
        .recover_stale_throttles()
        .await
        .expect("recover");
    assert_eq!(restored, vec![fixture.downloader_id]);
    {
        let state = fixture.mock.state();
        assert_eq!(state.up_rate_limit, 500_000);
        assert_eq!(state.dl_rate_limit, 1_000_000);
        assert_eq!(state.set_upload_calls.last().copied(), Some(500_000));
        assert_eq!(state.set_download_calls.last().copied(), Some(1_000_000));
        assert_eq!(state.resume_calls.len(), 1);
        assert_eq!(
            state.resume_calls[0],
            vec![HASH_DOWNLOADING.to_owned(), HASH_PAUSED.to_owned()]
        );
    }
    let stored = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert!(!stored.active);
    assert!(stored.paused_hashes.is_empty());
}

#[tokio::test]
async fn five_second_verification_reports_bypass_external_override_and_success() {
    let fixture = setup().await;
    {
        let mut state = fixture.mock.state();
        state.limit_utp_rate = false;
        state.limit_tcp_overhead = false;
    }
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    fixture
        .tracker
        .report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    fixture.service.tick().await.expect("apply");
    let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
    let applied = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row")
        .applied_up_limit_bytes
        .expect("applied");
    assert_eq!(applied, 8_704_000);

    // 超标实际上传 + uTP/TCP 开销未限 → utp_or_overhead_bypass_suspected。
    fixture.mock.state().up_info_speed = applied as u64 * 2;
    fixture.service.tick().await.expect("verify bypass");
    let verified = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert_eq!(verified.last_verification_ok, Some(false));
    assert_eq!(
        verified.last_diagnostic.as_deref(),
        Some(omni_engine::DIAG_UTP_OR_OVERHEAD_BYPASS)
    );
    assert_eq!(verified.last_observed_up_bps, Some(applied * 2));

    // 预检无风险，但下载器当前生效限速被外部覆盖 → external_limit_overridden。
    {
        let mut state = fixture.mock.state();
        state.limit_utp_rate = true;
        state.limit_tcp_overhead = true;
        state.reported_up_limit_override = Some(applied as u64 + 100_000);
        state.up_info_speed = applied as u64 * 2;
    }
    fixture.service.tick().await.expect("verify override");
    let verified = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert_eq!(verified.last_verification_ok, Some(false));
    assert_eq!(
        verified.last_diagnostic.as_deref(),
        Some(omni_engine::DIAG_EXTERNAL_LIMIT_OVERRIDDEN)
    );

    // 恢复一致限速且速率正常 → 校验通过并清除诊断。
    {
        let mut state = fixture.mock.state();
        state.reported_up_limit_override = None;
        state.up_rate_limit = applied as u64;
        state.up_info_speed = 100_000;
    }
    fixture.service.tick().await.expect("verify ok");
    let verified = repo
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert_eq!(verified.last_verification_ok, Some(true));
    assert_eq!(verified.last_diagnostic, None);
    assert_eq!(verified.last_observed_up_bps, Some(100_000));
}

#[test]
fn ipv4_mapped_ipv6_is_lan() {
    assert!(is_lan_ip("::ffff:192.168.1.10".parse().expect("ip")));
    assert!(is_lan_ip("::ffff:10.0.0.1".parse().expect("ip")));
    assert!(!is_lan_ip("::ffff:8.8.8.8".parse().expect("ip")));
    assert!(!is_lan_ip("100.64.0.1".parse().expect("ip")));
}
