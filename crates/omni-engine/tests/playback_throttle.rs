//! 播放智能限速引擎集成测试（本地 mock qBittorrent / Transmission，无外网）。

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{Harness, spawn_router};
use omni_clients::{CircuitState, ScraperConfig};
use omni_core::{PlaybackSessionTracker, SpeedLimit};
use omni_engine::{LiveDownloadQuery, PlaybackThrottleService};
use omni_storage::{
    DownloaderKind, DownloaderPatch, DownloaderRecord, NewDownloader, NewUser,
    PlaybackThrottleConfigPatch, PlaybackThrottleRepo, PlaybackThrottleState, ThrottleLedger,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Default)]
struct Gate {
    hold: AtomicBool,
    started: Notify,
    release: Notify,
}

impl Gate {
    async fn wait(&self) {
        if self.hold.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
    }
}

fn form_map(body: &[u8]) -> HashMap<String, String> {
    body.split(|byte| *byte == b'&')
        .filter_map(|pair| {
            let text = String::from_utf8_lossy(pair);
            let (key, value) = text.split_once('=')?;
            Some((
                key.to_owned(),
                url::form_urlencoded::parse(value.as_bytes())
                    .next()
                    .map(|(value, _)| value.into_owned())
                    .unwrap_or_default(),
            ))
        })
        .collect()
}

#[derive(Default)]
struct QbState {
    regular_up: u64,
    regular_dl: u64,
    alt_up: u64,
    alt_dl: u64,
    alt_speed: bool,
    up_speed: u64,
    dl_speed: u64,
    requests: Vec<String>,
    set_preferences: Vec<Value>,
    limit_utp_rate: bool,
    limit_tcp_overhead: bool,
    fail_transfer_info: bool,
    fail_preferences: bool,
    fail_set_preferences: bool,
    lose_set_response: bool,
    delay_transfer_ms: u64,
    cookie: String,
    cookies: Vec<Option<String>>,
    password: String,
    failed_logins: u32,
    banned_until: Option<Instant>,
    ban_duration: Duration,
    login_requests: usize,
    fail_login_status: Option<u16>,
}

#[derive(Clone)]
struct QbMock {
    inner: Arc<Mutex<QbState>>,
    gate: Arc<Gate>,
}

impl QbMock {
    fn new(regular_up: u64, alt_up: u64) -> Self {
        Self {
            gate: Arc::new(Gate::default()),
            inner: Arc::new(Mutex::new(QbState {
                regular_up,
                alt_up,
                limit_utp_rate: true,
                limit_tcp_overhead: true,
                cookie: "throttle-sid".to_owned(),
                password: "{{SECRET_8n4pe5mg}}".to_owned(),
                ban_duration: Duration::from_secs(3600),
                ..QbState::default()
            })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, QbState> {
        self.inner.lock().expect("qb lock")
    }

    fn requests(&self) -> Vec<String> {
        self.state().requests.clone()
    }
}

async fn spawn_qb_mock(mock: QbMock) -> SocketAddr {
    let router = Router::new()
        .route("/api/v2/auth/login", post(qb_login))
        .route("/api/v2/app/version", get(qb_version))
        .route("/api/v2/app/preferences", get(qb_preferences))
        .route("/api/v2/app/setPreferences", post(qb_set_preferences))
        .route("/api/v2/transfer/info", get(qb_transfer_info))
        .route(
            "/api/v2/transfer/speedLimitsMode",
            get(qb_speed_limits_mode),
        )
        .fallback(qb_fallback)
        .with_state(mock);
    spawn_router(router).await
}

async fn qb_login(State(mock): State<QbMock>, body: Bytes) -> Response {
    mock.gate.wait().await;
    let mut state = mock.state();
    state.login_requests += 1;
    if let Some(status) = state.fail_login_status {
        return (
            StatusCode::from_u16(status).expect("login status"),
            "login failed",
        )
            .into_response();
    }
    let now = Instant::now();
    if let Some(until) = state.banned_until {
        if now < until {
            return (
                StatusCode::FORBIDDEN,
                "Your IP address has been banned after too many failed authentication attempts.",
            )
                .into_response();
        }
        state.banned_until = None;
        state.failed_logins = 0;
    }
    let form = form_map(&body);
    let ok = form.get("username").map(String::as_str) == Some("admin")
        && form.get("password").map(String::as_str) == Some(state.password.as_str());
    if !ok {
        state.failed_logins += 1;
        if state.failed_logins >= 5 {
            state.banned_until = Some(now + state.ban_duration);
        }
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    state.failed_logins = 0;
    let cookie = format!("SID={}; HttpOnly; Path=/", state.cookie);
    (
        StatusCode::OK,
        [(
            SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("cookie header"),
        )],
        "Ok.",
    )
        .into_response()
}

fn qb_authenticated(headers: &HeaderMap, state: &QbState) -> bool {
    let expected = format!("SID={}", state.cookie);
    headers.get("cookie").and_then(|value| value.to_str().ok()) == Some(expected.as_str())
}

async fn qb_version(State(mock): State<QbMock>, headers: HeaderMap) -> Response {
    let state = mock.state();
    if !qb_authenticated(&headers, &state) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    (StatusCode::OK, "v5.0.0").into_response()
}

async fn qb_preferences(State(mock): State<QbMock>, headers: HeaderMap) -> Response {
    let mut state = mock.state();
    state
        .requests
        .push("GET /api/v2/app/preferences".to_owned());
    state.cookies.push(
        headers
            .get("cookie")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    );
    if !qb_authenticated(&headers, &state) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    if state.fail_preferences {
        return (StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response();
    }
    (
        StatusCode::OK,
        Json(json!({
            "limit_utp_rate": state.limit_utp_rate,
            "limit_tcp_overhead": state.limit_tcp_overhead,
            "dl_limit": state.regular_dl,
            "up_limit": state.regular_up,
            "alt_dl_limit": state.alt_dl,
            "alt_up_limit": state.alt_up
        })),
    )
        .into_response()
}

async fn qb_transfer_info(State(mock): State<QbMock>, headers: HeaderMap) -> Response {
    mock.gate.wait().await;
    let delay = mock.state().delay_transfer_ms;
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let mut state = mock.state();
    state.requests.push("GET /api/v2/transfer/info".to_owned());
    if !qb_authenticated(&headers, &state) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    if state.fail_transfer_info {
        return (StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response();
    }
    let (up_limit, dl_limit) = if state.alt_speed {
        (state.alt_up, state.alt_dl)
    } else {
        (state.regular_up, state.regular_dl)
    };
    (
        StatusCode::OK,
        Json(json!({
            "up_info_speed": state.up_speed,
            "dl_info_speed": state.dl_speed,
            "up_rate_limit": up_limit,
            "dl_rate_limit": dl_limit
        })),
    )
        .into_response()
}

async fn qb_speed_limits_mode(State(mock): State<QbMock>, headers: HeaderMap) -> Response {
    let state = mock.state();
    if !qb_authenticated(&headers, &state) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    (StatusCode::OK, if state.alt_speed { "1" } else { "0" }).into_response()
}

async fn qb_set_preferences(
    State(mock): State<QbMock>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = form_map(&body);
    let mut state = mock.state();
    state
        .requests
        .push("POST /api/v2/app/setPreferences".to_owned());
    if !qb_authenticated(&headers, &state) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let Some(payload) = form
        .get("json")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    else {
        return (StatusCode::BAD_REQUEST, "invalid json").into_response();
    };
    state.set_preferences.push(payload.clone());
    if state.fail_set_preferences {
        return (StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response();
    }
    if let Some(value) = payload.get("up_limit").and_then(Value::as_u64) {
        state.regular_up = value;
    }
    if let Some(value) = payload.get("dl_limit").and_then(Value::as_u64) {
        state.regular_dl = value;
    }
    if let Some(value) = payload.get("alt_up_limit").and_then(Value::as_u64) {
        state.alt_up = value;
    }
    if let Some(value) = payload.get("alt_dl_limit").and_then(Value::as_u64) {
        state.alt_dl = value;
    }
    if state.lose_set_response {
        return (StatusCode::INTERNAL_SERVER_ERROR, "response lost").into_response();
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
    record: DownloaderRecord,
    tracker: PlaybackSessionTracker,
    service: PlaybackThrottleService,
}

async fn setup_with_interval(
    label: &str,
    check_interval: Duration,
    regular_up: u64,
    alt_up: u64,
) -> Fixture {
    let harness = Harness::new(label, ScraperConfig::default()).await;
    let mock = QbMock::new(regular_up, alt_up);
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
    let record = harness
        .downloaders
        .get_by_id(downloader_id)
        .await
        .expect("downloader record")
        .expect("downloader exists");
    let tracker = PlaybackSessionTracker::new();
    let service = PlaybackThrottleService::new(
        PlaybackThrottleRepo::new(harness.db.pool().clone()),
        harness.downloaders.clone(),
        harness.http.clone(),
        tracker.clone(),
    )
    .with_check_interval(check_interval);
    Fixture {
        harness,
        mock,
        downloader_id,
        record,
        tracker,
        service,
    }
}

async fn setup() -> Fixture {
    setup_with_interval("playback-throttle", Duration::from_millis(40), 0, 0).await
}

async fn setup_alt() -> Fixture {
    setup_with_interval(
        "playback-throttle-alt",
        Duration::from_millis(40),
        20_000 * 1024,
        20_000 * 1024,
    )
    .await
}

fn enabled_config(total_upload_kib: i64, floor_kib: i64) -> PlaybackThrottleConfigPatch {
    PlaybackThrottleConfigPatch {
        enabled: Some(true),
        total_upload_kib: Some(total_upload_kib),
        wan_safety_factor: Some(1.5),
        min_upload_floor_kib: Some(floor_kib),
        lan_download_limit_kib: Some(0),
        cooldown_secs: Some(5),
        downloader_ids: Some(Vec::new()),
    }
}

fn both_config() -> PlaybackThrottleConfigPatch {
    PlaybackThrottleConfigPatch {
        enabled: Some(true),
        total_upload_kib: Some(10_000),
        wan_safety_factor: Some(1.5),
        min_upload_floor_kib: Some(256),
        lan_download_limit_kib: Some(500),
        cooldown_secs: Some(5),
        downloader_ids: Some(Vec::new()),
    }
}

fn wan_session(fixture: &Fixture, bitrate: u64) {
    fixture
        .tracker
        .report("wan", "8.8.8.8".parse().expect("ip"), Some(bitrate));
}

fn lan_session(fixture: &Fixture) {
    fixture
        .tracker
        .report("lan", "192.168.1.20".parse().expect("ip"), Some(5_000_000));
}

async fn repo_state(fixture: &Fixture) -> Option<PlaybackThrottleState> {
    PlaybackThrottleRepo::new(fixture.harness.db.pool().clone())
        .get_state(fixture.downloader_id)
        .await
        .expect("state")
}

async fn wait_check() {
    tokio::time::sleep(Duration::from_millis(60)).await;
}

async fn confirm_restore(fixture: &Fixture) {
    wait_check().await;
    fixture.service.tick().await.expect("confirm restore");
}

async fn confirm_restore_service(service: &PlaybackThrottleService) {
    wait_check().await;
    service.tick().await.expect("confirm restore");
}

fn restart_service(fixture: &Fixture) -> PlaybackThrottleService {
    PlaybackThrottleService::new(
        PlaybackThrottleRepo::new(fixture.harness.db.pool().clone()),
        fixture.harness.downloaders.clone(),
        fixture.harness.http.clone(),
        fixture.tracker.clone(),
    )
    .with_check_interval(Duration::from_millis(40))
}

const TARGET_UP: u64 = 8_739_840;

#[tokio::test]
async fn qb_alt_mode_switch_during_playback_caps_both_and_restores() {
    for initial_alt_speed in [false, true] {
        let fixture = setup_alt().await;
        fixture.mock.state().alt_speed = initial_alt_speed;
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("22:59 play start");
        assert_four(&fixture, TARGET_UP, TARGET_UP, 0, 0);
        let writes = fixture.mock.state().set_preferences.len();
        assert_eq!(writes, 1);

        fixture.mock.state().alt_speed = !initial_alt_speed;
        wait_check().await;
        fixture.service.tick().await.expect("23:00 alt mode switch");
        assert_four(&fixture, TARGET_UP, TARGET_UP, 0, 0);
        assert_eq!(fixture.mock.state().set_preferences.len(), writes);

        fixture.tracker.clear();
        fixture.service.tick().await.expect("cooldown start");
        assert_four(&fixture, TARGET_UP, TARGET_UP, 0, 0);
        tokio::time::sleep(Duration::from_millis(5_200)).await;
        fixture
            .service
            .tick()
            .await
            .expect("23:10 restore after cooldown");
        assert_four(&fixture, 20_000 * 1024, 20_000 * 1024, 0, 0);
        assert_no_mode_writes(&fixture);
    }
}

#[tokio::test]
async fn qb_alt_high_or_unlimited_is_capped_in_one_request_and_restored() {
    for (label, regular, alt) in [("high", 20_000 * 1024, 20_000 * 1024), ("unlimited", 0, 0)] {
        let fixture = setup().await;
        set_limits(&fixture, regular, alt, regular, alt);
        fixture.mock.state().alt_speed = true;
        fixture
            .service
            .update_config(both_config())
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        lan_session(&fixture);
        fixture.service.tick().await.expect("apply both");
        assert_four(&fixture, TARGET_UP, TARGET_UP, 500 * 1024, 500 * 1024);
        {
            let state = fixture.mock.state();
            assert_eq!(
                state.set_preferences.len(),
                1,
                "{label}: four values must be written in one setPreferences call"
            );
            let payload = &state.set_preferences[0];
            assert_eq!(payload["up_limit"], json!(TARGET_UP));
            assert_eq!(payload["dl_limit"], json!(500 * 1024));
            assert_eq!(payload["alt_up_limit"], json!(TARGET_UP));
            assert_eq!(payload["alt_dl_limit"], json!(500 * 1024));
            assert!(state.requests.iter().all(|request| {
                !request.contains("transfer/set") && !request.contains("toggleSpeedLimitsMode")
            }));
        }
        fixture.tracker.clear();
        fixture.service.restore_all().await.expect("restore");
        assert_four(&fixture, regular, alt, regular, alt);
    }
}

#[tokio::test]
async fn qb_alt_lower_than_target_is_not_written() {
    let fixture = setup_with_interval(
        "alt-lower",
        Duration::from_millis(40),
        20_000 * 1024,
        1024 * 1024,
    )
    .await;
    set_limits(
        &fixture,
        20_000 * 1024,
        1024 * 1024,
        20_000 * 1024,
        100 * 1024,
    );
    fixture.mock.state().alt_speed = true;
    fixture
        .service
        .update_config(both_config())
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    lan_session(&fixture);
    fixture.service.tick().await.expect("apply both");
    assert_four(&fixture, TARGET_UP, 1024 * 1024, 500 * 1024, 100 * 1024);
    {
        let state = fixture.mock.state();
        assert_eq!(state.set_preferences.len(), 1);
        let payload = &state.set_preferences[0];
        assert_eq!(payload["up_limit"], json!(TARGET_UP));
        assert_eq!(payload["dl_limit"], json!(500 * 1024));
        assert!(
            payload.get("alt_up_limit").is_none() && payload.get("alt_dl_limit").is_none(),
            "alt limits already below target must not be written at all: {payload}"
        );
    }
    assert_no_alt_writes(&fixture);
    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    assert_four(
        &fixture,
        20_000 * 1024,
        1024 * 1024,
        20_000 * 1024,
        100 * 1024,
    );
}

#[tokio::test]
async fn qb_alt_user_change_during_playback_is_preserved_after_restore() {
    let fixture =
        setup_with_interval("alt-user-change", Duration::from_millis(40), 0, 1024 * 1024).await;
    fixture.mock.state().alt_speed = true;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply WAN");
    assert_four(&fixture, TARGET_UP, 1024 * 1024, 0, 0);
    assert!(
        fixture.mock.state().set_preferences[0]
            .get("alt_up_limit")
            .is_none()
    );

    fixture.mock.state().alt_up = 20_000 * 1024;
    wait_check().await;
    fixture.service.tick().await.expect("reapply changed alt");
    assert_four(&fixture, TARGET_UP, TARGET_UP, 0, 0);
    assert_eq!(
        fixture.mock.state().set_preferences.last().expect("write")["alt_up_limit"],
        json!(TARGET_UP)
    );

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    assert_four(&fixture, 0, 20_000 * 1024, 0, 0);
}

fn set_limits(fixture: &Fixture, regular_up: u64, alt_up: u64, regular_dl: u64, alt_dl: u64) {
    let mut state = fixture.mock.state();
    state.regular_up = regular_up;
    state.alt_up = alt_up;
    state.regular_dl = regular_dl;
    state.alt_dl = alt_dl;
}

fn assert_four(fixture: &Fixture, regular_up: u64, alt_up: u64, regular_dl: u64, alt_dl: u64) {
    let state = fixture.mock.state();
    assert_eq!(state.regular_up, regular_up, "regular_up");
    assert_eq!(state.alt_up, alt_up, "alt_up");
    assert_eq!(state.regular_dl, regular_dl, "regular_dl");
    assert_eq!(state.alt_dl, alt_dl, "alt_dl");
}

fn assert_no_alt_writes(fixture: &Fixture) {
    {
        let state = fixture.mock.state();
        assert!(
            state
                .set_preferences
                .iter()
                .all(|payload| payload.get("alt_up_limit").is_none()
                    && payload.get("alt_dl_limit").is_none())
        );
    }
    assert_no_mode_writes(fixture);
}

fn assert_no_mode_writes(fixture: &Fixture) {
    let state = fixture.mock.state();
    assert!(
        state.set_preferences.iter().all(|payload| {
            payload.get("alt-speed-enabled").is_none() && payload.get("alt_speed_enabled").is_none()
        }),
        "must never write an alt-speed-enabled switch"
    );
    assert!(state.requests.iter().all(|request| {
        !request.contains("transfer/set") && !request.contains("toggleSpeedLimitsMode")
    }));
}

#[tokio::test]
async fn wan_and_lan_directions_are_independent_and_share_one_write() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(both_config())
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    lan_session(&fixture);
    fixture.service.tick().await.expect("apply both");
    {
        let state = fixture.mock.state();
        assert_eq!(state.regular_up, TARGET_UP);
        assert_eq!(state.regular_dl, 500 * 1024);
        assert_eq!(
            state.set_preferences.len(),
            1,
            "both directions must be written in one setPreferences call"
        );
        let payload = &state.set_preferences[0];
        assert_eq!(payload["up_limit"], json!(TARGET_UP));
        assert_eq!(payload["dl_limit"], json!(500 * 1024));
    }
    // 外网结束但局域网仍在播：上传保持冷却旧值，下载继续限速。
    fixture.tracker.clear();
    lan_session(&fixture);
    wait_check().await;
    fixture.service.tick().await.expect("WAN ended");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().regular_dl, 500 * 1024);

    // 仅下载方向先结束：下载保持冷却旧值，上传继续限速。
    fixture.tracker.clear();
    wan_session(&fixture, 8_000_000);
    wait_check().await;
    fixture.service.tick().await.expect("LAN ended");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().regular_dl, 500 * 1024);

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(fixture.mock.state().regular_dl, 0);
}

#[tokio::test]
async fn idle_enabled_without_sessions_or_ledger_does_not_touch_db_or_network() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    let requests_before = fixture.mock.requests().len();
    sqlx::query("DROP TABLE playback_throttle_state")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop state table");
    sqlx::query("DROP TABLE playback_throttle_config")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop config table");
    fixture.service.tick().await.expect("idle tick");
    fixture.service.tick().await.expect("idle tick again");
    assert_eq!(fixture.mock.requests().len(), requests_before);
}

#[tokio::test]
async fn disabled_by_default_playback_never_calls_downloader_or_database() {
    let fixture = setup().await;
    wan_session(&fixture, 8_000_000);
    lan_session(&fixture);
    let status = fixture.service.status().await.expect("status");
    assert!(!status.config.enabled);
    assert_eq!(status.wan_sessions, 1);
    assert_eq!(status.lan_sessions, 1);
    assert_eq!(status.wan_total_bitrate_bps, 8_000_000);
    fixture.service.tick().await.expect("settle empty state");
    sqlx::query("DROP TABLE playback_throttle_state")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop state table");
    sqlx::query("DROP TABLE playback_throttle_config")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop config table");
    fixture.service.tick().await.expect("tick disabled");
    fixture.service.tick().await.expect("tick disabled again");
    assert!(fixture.mock.requests().is_empty());
}

#[tokio::test]
async fn wan_keeps_lower_user_limit_and_only_writes_upload_direction() {
    let fixture = setup_with_interval("lower-limit", Duration::from_millis(40), 200_000, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply WAN");
    {
        let state = fixture.mock.state();
        assert_eq!(
            state.regular_up, 200_000,
            "lower original must not be raised"
        );
        assert_eq!(state.alt_up, TARGET_UP, "unlimited alt must be capped");
        assert_eq!(state.set_preferences.len(), 1);
        let payload = &state.set_preferences[0];
        assert!(
            payload.get("up_limit").is_none(),
            "regular limit below target must not be written"
        );
        assert_eq!(payload["alt_up_limit"], json!(TARGET_UP));
        assert_eq!(state.regular_dl, 0);
        assert_eq!(state.alt_dl, 0);
    }
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(
        stored.ledgers[0].baseline.map(|limit| limit.bytes),
        Some(200_000)
    );
    assert_eq!(stored.ledgers[0].written, vec![200_000]);
    assert_eq!(stored.ledgers[2].written, vec![TARGET_UP]);
}

#[tokio::test]
async fn wan_applies_reserved_upload_target_and_restores_after_cooldown() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply WAN");
    {
        let state = fixture.mock.state();
        assert_eq!(state.regular_up, TARGET_UP);
        assert_eq!(state.regular_dl, 0);
        assert_eq!(state.set_preferences.len(), 1);
    }
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].baseline.map(|limit| limit.bytes), Some(0));
    assert_eq!(stored.ledgers[0].written, vec![TARGET_UP]);
    let playing = fixture.service.status().await.expect("status");
    assert_eq!(
        playing.restore_pending_secs, None,
        "playing must not report a restore countdown"
    );

    fixture.tracker.clear();
    fixture.service.tick().await.expect("cooldown start");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let status = fixture.service.status().await.expect("status");
    assert!(status.restore_pending_secs.is_some());

    tokio::time::sleep(Duration::from_millis(5_200)).await;
    fixture
        .service
        .tick()
        .await
        .expect("restore after cooldown");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore(&fixture).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn external_change_during_playback_is_reapplied_and_restored_as_new_baseline() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    fixture.mock.state().regular_up = 20_000 * 1024;
    wait_check().await;
    fixture.service.tick().await.expect("reapply after drift");
    {
        let state = fixture.mock.state();
        assert_eq!(state.regular_up, TARGET_UP, "drift must be re-capped");
    }
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(
        stored.ledgers[0].baseline.map(|limit| limit.bytes),
        Some(20_000 * 1024)
    );

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    assert_eq!(fixture.mock.state().regular_up, 20_000 * 1024);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore(&fixture).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn release_leaves_external_value_untouched_when_changed_before_restore() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.mock.state().regular_up = 20_000 * 1024;
    let writes_before = fixture.mock.state().set_preferences.len();
    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    {
        let state = fixture.mock.state();
        assert_eq!(state.regular_up, 20_000 * 1024);
        assert_eq!(state.alt_up, 0, "owned alt limit still restores");
        assert_eq!(state.set_preferences.len(), writes_before + 1);
        let payload = state.set_preferences.last().expect("restore write");
        assert!(payload.get("up_limit").is_none());
        assert_eq!(payload["alt_up_limit"], json!(0));
    }
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(
        pending.ledgers[0].is_occupied(),
        "external upload waits for readback too"
    );
    assert!(
        pending.ledgers[2].is_occupied(),
        "owned alt waits for readback"
    );
    confirm_restore(&fixture).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn restore_during_playback_stays_released_until_all_sessions_end() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.service.restore_all().await.expect("manual restore");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let writes = fixture.mock.state().set_preferences.len();
    fixture.service.tick().await.expect("still playing");
    wait_check().await;
    fixture.service.tick().await.expect("still playing again");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(fixture.mock.state().set_preferences.len(), writes);

    fixture.tracker.clear();
    fixture.service.tick().await.expect("all sessions ended");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("new playback applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[tokio::test]
async fn crash_before_set_cleans_up_without_leaving_limit() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.state().fail_set_preferences = true;
    fixture.service.tick().await.expect("tick records failure");
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].written, vec![TARGET_UP]);
    assert_eq!(fixture.mock.state().regular_up, 0);

    fixture.tracker.clear();
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_four(&fixture, 0, 0, 0, 0);
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn restart_after_apply_restores_baseline() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].written, vec![TARGET_UP]);
    assert_eq!(stored.ledgers[2].written, vec![TARGET_UP]);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().alt_up, TARGET_UP);

    fixture.tracker.clear();
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn crash_release_before_restore_write_retries_on_restart() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.mock.state().fail_set_preferences = true;
    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore attempt");
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].written, vec![TARGET_UP]);
    assert_eq!(stored.ledgers[2].written, vec![TARGET_UP]);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().alt_up, TARGET_UP);

    fixture.mock.state().fail_set_preferences = false;
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_four(&fixture, 0, 0, 0, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn crash_after_restore_write_keeps_ledger_and_retries_until_confirmed() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore attempt");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(fixture.mock.state().alt_up, 0);
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].written, vec![TARGET_UP]);
    assert_eq!(stored.ledgers[2].written, vec![TARGET_UP]);
    assert!(stored.ledgers[0].is_occupied());
    assert!(stored.ledgers[2].is_occupied());

    // 下载器没来得及把还原值落盘就重启：读回旧限速，必须再写一次原值。
    fixture.mock.state().regular_up = TARGET_UP;
    fixture.mock.state().alt_up = TARGET_UP;
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("retry restore");
    assert_eq_original(&fixture);
    let pending = repo_state(&fixture).await.expect("retry ledger kept");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert_eq_original(&fixture);
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn limits_stay_untouched_when_the_ledger_cannot_be_saved() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    sqlx::query(
        "CREATE TRIGGER refuse_ledger BEFORE INSERT ON playback_throttle_state \
         BEGIN SELECT RAISE(ABORT, 'ledger refused'); END",
    )
    .execute(fixture.harness.db.pool())
    .await
    .expect("refuse ledger writes");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("tick");
    assert!(
        fixture.mock.state().set_preferences.is_empty(),
        "a limit without a saved ledger could never be undone"
    );

    sqlx::query("DROP TRIGGER refuse_ledger")
        .execute(fixture.harness.db.pool())
        .await
        .expect("accept ledger writes");
    restart_service(&fixture).tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[tokio::test]
async fn corrupt_ledger_errors_reconcile_without_writes_and_keeps_row() {
    let fixture = setup_with_interval("corrupt-ledger", Duration::from_millis(40), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    seed_corrupt_ledger(&fixture).await;
    let requests_before = fixture.mock.state().requests.len();
    let error = fixture
        .service
        .tick()
        .await
        .expect_err("corrupt ledger must error");
    assert!(
        matches!(
            error,
            omni_engine::PlaybackThrottleError::Storage(omni_storage::StorageError::CorruptData(_))
        ),
        "{error:?}"
    );
    assert_eq!(fixture.mock.state().requests.len(), requests_before);
    let raw: String = sqlx::query_scalar(
        "SELECT ledger_json FROM playback_throttle_state WHERE downloader_id = ?",
    )
    .bind(fixture.downloader_id)
    .fetch_one(fixture.harness.db.pool())
    .await
    .expect("raw row");
    assert_eq!(raw, "not-json");
}

#[tokio::test]
async fn delete_downloader_releases_when_circuit_is_open() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert!(repo_state(&fixture).await.is_some());

    trip_circuit(&fixture);

    fixture.mock.state().fail_preferences = false;
    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete")
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "delete must evict the open circuit and restore the limit before removing the ledger"
    );
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn restore_all_and_disable_release_immediately_after_circuit_opens() {
    for disable in [false, true] {
        let label = if disable {
            "circuit-disable"
        } else {
            "circuit-restore"
        };
        let fixture = setup_with_interval(label, Duration::from_millis(5), 0, 0).await;
        wan_session(&fixture, 8_000_000);
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
        fail_into_open_circuit(&fixture).await;
        assert_eq!(
            fixture.mock.state().regular_up,
            TARGET_UP,
            "{label}: limit stays applied while circuit is open"
        );
        if disable {
            fixture
                .service
                .update_config(PlaybackThrottleConfigPatch {
                    enabled: Some(false),
                    ..PlaybackThrottleConfigPatch::default()
                })
                .await
                .expect("disable");
        } else {
            fixture.tracker.clear();
            fixture.service.restore_all().await.expect("restore");
        }
        assert_eq!(
            fixture.mock.state().regular_up,
            0,
            "{label}: must release immediately without waiting for circuit/backoff"
        );
        assert_eq!(
            fixture
                .harness
                .http
                .downloader_controls()
                .state(&fixture.record)
                .breaker
                .state(),
            CircuitState::Open,
            "{label}: release must work without clearing the user circuit"
        );
        assert!(
            all_states(&fixture.harness).await.len() == 1,
            "{label}: restore waits for readback"
        );
        wait_check().await;
        fixture.service.tick().await.expect("confirm release");
        assert!(
            all_states(&fixture.harness).await.is_empty(),
            "{label}: ledger must be cleared after readback"
        );
    }
}

#[tokio::test]
async fn delete_downloader_succeeds_with_corrupt_ledger() {
    let fixture = setup().await;
    seed_corrupt_ledger(&fixture).await;
    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete must not be blocked by corrupt ledger")
    );
    assert!(
        fixture
            .harness
            .downloaders
            .get_by_id(fixture.downloader_id)
            .await
            .expect("get downloader")
            .is_none()
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playback_throttle_state WHERE downloader_id = ?")
            .bind(fixture.downloader_id)
            .fetch_one(fixture.harness.db.pool())
            .await
            .expect("count ledger rows");
    assert_eq!(rows, 0, "delete must cascade the corrupt ledger row");
}

#[tokio::test]
async fn delete_downloader_ignores_another_corrupt_ledger() {
    let fixture = setup().await;
    let (other_id, _other_addr) =
        add_qb_downloader(&fixture.harness, QbMock::new(0, 0), "qb-other").await;
    sqlx::query(
        "INSERT INTO playback_throttle_state (downloader_id, ledger_json, endpoint) \
         VALUES (?, 'not-json', '')",
    )
    .bind(other_id)
    .execute(fixture.harness.db.pool())
    .await
    .expect("seed corrupt ledger for other downloader");

    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete must succeed even when another ledger is corrupt")
    );
    assert!(
        fixture
            .harness
            .downloaders
            .get_by_id(fixture.downloader_id)
            .await
            .expect("get downloader")
            .is_none()
    );
    assert!(
        fixture
            .harness
            .downloaders
            .get_by_id(other_id)
            .await
            .expect("get other downloader")
            .is_some(),
        "the unrelated downloader must remain"
    );
}

#[tokio::test]
async fn delete_downloader_succeeds_with_unreadable_downloader_row() {
    let fixture = setup().await;
    sqlx::query("UPDATE downloaders SET default_tags = 'not-json' WHERE id = ?")
        .bind(fixture.downloader_id)
        .execute(fixture.harness.db.pool())
        .await
        .expect("corrupt downloader row");
    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete must not be blocked by corrupt downloader row")
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloaders WHERE id = ?")
        .bind(fixture.downloader_id)
        .fetch_one(fixture.harness.db.pool())
        .await
        .expect("count downloaders");
    assert_eq!(count, 0, "corrupt downloader row must still be deleted");
}

#[tokio::test]
async fn update_address_with_corrupt_ledger_keeps_row_and_limit_error() {
    let fixture = setup().await;
    seed_corrupt_ledger(&fixture).await;
    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                base_url: Some("http://127.0.0.1:1".to_owned()),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update must not be blocked by corrupt ledger")
        .expect("downloader exists");
    assert_eq!(updated.base_url, "http://127.0.0.1:1");
    let error = fixture
        .service
        .tick()
        .await
        .expect_err("limit engine must keep reporting corrupt ledger");
    assert!(
        matches!(
            error,
            omni_engine::PlaybackThrottleError::Storage(omni_storage::StorageError::CorruptData(_))
        ),
        "{error:?}"
    );
    let raw: String = sqlx::query_scalar(
        "SELECT ledger_json FROM playback_throttle_state WHERE downloader_id = ?",
    )
    .bind(fixture.downloader_id)
    .fetch_one(fixture.harness.db.pool())
    .await
    .expect("raw row");
    assert_eq!(raw, "not-json", "corrupt ledger must be kept");
}

fn assert_eq_original(fixture: &Fixture) {
    assert_four(fixture, 0, 0, 0, 0);
}

#[tokio::test]
async fn offline_downloader_uses_backoff_not_every_tick() {
    let fixture = setup_with_interval("offline-backoff", Duration::from_millis(100), 0, 0).await;
    fixture.mock.state().fail_transfer_info = true;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("first failure");
    let transfer_requests = |fixture: &Fixture| {
        fixture
            .mock
            .requests()
            .iter()
            .filter(|request| request.as_str() == "GET /api/v2/transfer/info")
            .count()
    };
    assert_eq!(transfer_requests(&fixture), 1);
    fixture
        .service
        .tick()
        .await
        .expect("immediate tick skipped");
    assert_eq!(transfer_requests(&fixture), 1);
    tokio::time::sleep(Duration::from_millis(120)).await;
    fixture.service.tick().await.expect("retry after 1x");
    assert_eq!(transfer_requests(&fixture), 2);
    fixture
        .service
        .tick()
        .await
        .expect("immediate tick skipped again");
    assert_eq!(transfer_requests(&fixture), 2);
    tokio::time::sleep(Duration::from_millis(220)).await;
    fixture.service.tick().await.expect("retry after 2x");
    assert_eq!(transfer_requests(&fixture), 3);
}

#[tokio::test]
async fn preflight_reports_qb_bypass_risks_from_one_snapshot() {
    let fixture = setup_alt().await;
    fixture.mock.state().alt_speed = true;
    fixture.mock.state().limit_utp_rate = false;
    fixture.mock.state().limit_tcp_overhead = false;
    let entries = fixture.service.preflight(None).await.expect("preflight");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert!(entry.ok);
    assert!(
        entry
            .bypass_risks
            .iter()
            .any(|risk| risk == "qb_utp_rate_not_limited")
    );
    assert!(
        entry
            .bypass_risks
            .iter()
            .any(|risk| risk == "qb_tcp_overhead_not_limited")
    );
    let state = fixture.mock.state();
    assert_eq!(
        state
            .requests
            .iter()
            .filter(|request| *request == "GET /api/v2/transfer/info")
            .count(),
        1,
        "preflight must read transfer info once"
    );
    assert_eq!(
        state
            .requests
            .iter()
            .filter(|request| *request == "GET /api/v2/app/preferences")
            .count(),
        1,
        "preflight must read preferences once"
    );
    assert!(state.requests.iter().all(|request| {
        !request.contains("setPreferences") && !request.contains("toggleSpeedLimitsMode")
    }));
}

#[derive(Clone)]
struct TrMock {
    inner: Arc<Mutex<TrState>>,
    gate: Arc<Gate>,
}

struct TrState {
    session: Value,
    set_arguments: Vec<Value>,
    fail_set: bool,
    lose_set_response: bool,
    authorization: String,
    session_id: String,
}

impl TrMock {
    fn new(session: Value) -> Self {
        Self {
            gate: Arc::new(Gate::default()),
            inner: Arc::new(Mutex::new(TrState {
                session,
                set_arguments: Vec::new(),
                fail_set: false,
                lose_set_response: false,
                authorization: "Basic YWRtaW46e3tTRUNSRVRfOG40cGU1bWd9fQ==".to_owned(),
                session_id: "tr-session-1".to_owned(),
            })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, TrState> {
        self.inner.lock().expect("tr lock")
    }
}

async fn tr_rpc(
    State(mock): State<TrMock>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    mock.gate.wait().await;
    {
        let state = mock.state();
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some(state.authorization.as_str())
        {
            return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
        }
        if headers
            .get("x-transmission-session-id")
            .and_then(|value| value.to_str().ok())
            != Some(state.session_id.as_str())
        {
            return (
                StatusCode::CONFLICT,
                [(
                    "X-Transmission-Session-Id",
                    HeaderValue::from_str(&state.session_id).expect("session id header"),
                )],
                "Conflict",
            )
                .into_response();
        }
    }
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let arguments = payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut state = mock.state();
    match method.as_str() {
        "session-get" => (
            StatusCode::OK,
            Json(json!({"result": "success", "arguments": state.session.clone()})),
        )
            .into_response(),
        "session-set" => {
            state.set_arguments.push(arguments.clone());
            if state.fail_set {
                return (
                    StatusCode::OK,
                    Json(json!({"result": "failure", "arguments": {}})),
                )
                    .into_response();
            }
            if let (Some(session), Some(object)) =
                (state.session.as_object_mut(), arguments.as_object())
            {
                for (key, value) in object {
                    session.insert(key.clone(), value.clone());
                }
            }
            if state.lose_set_response {
                return (StatusCode::INTERNAL_SERVER_ERROR, "response lost").into_response();
            }
            (
                StatusCode::OK,
                Json(json!({"result": "success", "arguments": {}})),
            )
                .into_response()
        }
        "session-stats" => (
            StatusCode::OK,
            Json(json!({
                "result": "success",
                "arguments": {"uploadSpeed": 0, "downloadSpeed": 0}
            })),
        )
            .into_response(),
        _ => (
            StatusCode::OK,
            Json(json!({"result": "success", "arguments": {}})),
        )
            .into_response(),
    }
}

async fn spawn_transmission_mock(mock: TrMock) -> SocketAddr {
    let router = Router::new()
        .route("/transmission/rpc", post(tr_rpc))
        .with_state(mock);
    spawn_router(router).await
}

async fn setup_transmission(
    label: &str,
    session: Value,
) -> (
    Harness,
    TrMock,
    i64,
    PlaybackSessionTracker,
    PlaybackThrottleService,
) {
    let harness = Harness::new(label, ScraperConfig::default()).await;
    let mock = TrMock::new(session);
    let addr = spawn_transmission_mock(mock.clone()).await;
    let downloader_id = harness
        .downloaders
        .create(&NewDownloader {
            name: "tr-mock".to_owned(),
            kind: DownloaderKind::Transmission,
            base_url: format!("http://{addr}"),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: None,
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
    .with_check_interval(Duration::from_millis(40));
    (harness, mock, downloader_id, tracker, service)
}

#[derive(Clone, Copy, Debug)]
enum MatrixKind {
    Qbittorrent,
    Transmission,
}

#[derive(Clone, Copy, Debug)]
enum WriteOutcome {
    Ok,
    Fail,
    Lost,
}

#[derive(Clone, Copy, Debug)]
enum Readback {
    Original,
    Old,
    UserNew,
}

enum MatrixMock {
    Qb(QbMock),
    Tr(TrMock),
}

impl MatrixMock {
    fn set_upload(&self, bytes: u64, enabled: bool) {
        match self {
            Self::Qb(mock) => mock.state().regular_up = if enabled { bytes } else { 0 },
            Self::Tr(mock) => {
                let mut state = mock.state();
                state.session["speed-limit-up"] = json!(bytes / 1_000);
                state.session["speed-limit-up-enabled"] = json!(enabled);
            }
        }
    }

    fn upload(&self) -> SpeedLimit {
        match self {
            Self::Qb(mock) => {
                let bytes = mock.state().regular_up;
                SpeedLimit {
                    bytes,
                    enabled: bytes > 0,
                }
            }
            Self::Tr(mock) => {
                let state = mock.state();
                SpeedLimit {
                    bytes: state.session["speed-limit-up"].as_u64().unwrap_or(0) * 1_000,
                    enabled: state.session["speed-limit-up-enabled"].as_bool() == Some(true),
                }
            }
        }
    }

    fn set_write_outcome(&self, outcome: WriteOutcome) {
        let fail = matches!(outcome, WriteOutcome::Fail);
        let lose = matches!(outcome, WriteOutcome::Lost);
        match self {
            Self::Qb(mock) => {
                let mut state = mock.state();
                state.fail_set_preferences = fail;
                state.lose_set_response = lose;
            }
            Self::Tr(mock) => {
                let mut state = mock.state();
                state.fail_set = fail;
                state.lose_set_response = lose;
            }
        }
    }

    fn writes(&self) -> usize {
        match self {
            Self::Qb(mock) => mock.state().set_preferences.len(),
            Self::Tr(mock) => mock.state().set_arguments.len(),
        }
    }
}

struct MatrixFixture {
    harness: Harness,
    downloader_id: i64,
    tracker: PlaybackSessionTracker,
    service: PlaybackThrottleService,
    mock: MatrixMock,
}

impl MatrixFixture {
    fn restart(&self) -> PlaybackThrottleService {
        PlaybackThrottleService::new(
            PlaybackThrottleRepo::new(self.harness.db.pool().clone()),
            self.harness.downloaders.clone(),
            self.harness.http.clone(),
            self.tracker.clone(),
        )
        .with_check_interval(Duration::from_millis(40))
    }

    async fn state(&self) -> Option<PlaybackThrottleState> {
        repo_state_raw(&self.harness, self.downloader_id).await
    }
}

async fn repo_state_raw(harness: &Harness, downloader_id: i64) -> Option<PlaybackThrottleState> {
    PlaybackThrottleRepo::new(harness.db.pool().clone())
        .get_state(downloader_id)
        .await
        .expect("state")
}

async fn setup_matrix(kind: MatrixKind, baseline: SpeedLimit, target: u64) -> MatrixFixture {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let label = format!(
        "throttle-matrix-{kind:?}-{}",
        NEXT.fetch_add(1, Ordering::SeqCst)
    );
    let harness = Harness::new(&label, ScraperConfig::default()).await;
    let (mock, addr) = match kind {
        MatrixKind::Qbittorrent => {
            let mock = QbMock::new(0, 0);
            let addr = spawn_qb_mock(mock.clone()).await;
            (MatrixMock::Qb(mock), addr)
        }
        MatrixKind::Transmission => {
            let mock = TrMock::new(json!({
                "version": "4.0.6",
                "speed-limit-up": 0,
                "speed-limit-up-enabled": false,
                "speed-limit-down": 0,
                "speed-limit-down-enabled": false,
                "alt-speed-up": 0,
                "alt-speed-down": 0,
                "alt-speed-enabled": false,
                "utp-enabled": true
            }));
            let addr = spawn_transmission_mock(mock.clone()).await;
            (MatrixMock::Tr(mock), addr)
        }
    };
    let downloader_kind = match kind {
        MatrixKind::Qbittorrent => DownloaderKind::Qbittorrent,
        MatrixKind::Transmission => DownloaderKind::Transmission,
    };
    let downloader_id = harness
        .downloaders
        .create(&NewDownloader {
            name: format!("{label}-downloader"),
            kind: downloader_kind,
            base_url: format!("http://{addr}"),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: true,
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("matrix downloader")
        .id;
    let tracker = PlaybackSessionTracker::new();
    let service = PlaybackThrottleService::new(
        PlaybackThrottleRepo::new(harness.db.pool().clone()),
        harness.downloaders.clone(),
        harness.http.clone(),
        tracker.clone(),
    )
    .with_check_interval(Duration::from_millis(40));
    mock.set_upload(target, true);
    let mut state = PlaybackThrottleState::new(downloader_id);
    state.ledgers[0] = ThrottleLedger {
        baseline: Some(baseline),
        written: vec![target],
    };
    PlaybackThrottleRepo::new(harness.db.pool().clone())
        .save_state(&state)
        .await
        .expect("matrix state");
    MatrixFixture {
        harness,
        downloader_id,
        tracker,
        service,
        mock,
    }
}

#[tokio::test]
async fn restore_confirmation_matrix() {
    const QB_TARGET: u64 = TARGET_UP;
    const TR_TARGET: u64 = 8_739_000;
    const USER_NEW: SpeedLimit = SpeedLimit {
        bytes: 2_000_000,
        enabled: true,
    };
    let variants = [
        (
            "qb-unlimited",
            MatrixKind::Qbittorrent,
            SpeedLimit {
                bytes: 0,
                enabled: false,
            },
            QB_TARGET,
        ),
        (
            "qb-limited",
            MatrixKind::Qbittorrent,
            SpeedLimit {
                bytes: 500_736,
                enabled: true,
            },
            QB_TARGET,
        ),
        (
            "tr-switch-off",
            MatrixKind::Transmission,
            SpeedLimit {
                bytes: 500_000,
                enabled: false,
            },
            TR_TARGET,
        ),
        (
            "tr-switch-on",
            MatrixKind::Transmission,
            SpeedLimit {
                bytes: 500_000,
                enabled: true,
            },
            TR_TARGET,
        ),
    ];
    for (variant, kind, baseline, target) in variants {
        for outcome in [WriteOutcome::Ok, WriteOutcome::Fail, WriteOutcome::Lost] {
            for readback in [Readback::Original, Readback::Old, Readback::UserNew] {
                let label = format!("{variant}/{outcome:?}/{readback:?}");
                let fixture = setup_matrix(kind, baseline, target).await;
                fixture.mock.set_write_outcome(outcome);
                fixture
                    .service
                    .restore_all()
                    .await
                    .expect("restore request");
                let after_write = fixture.mock.upload();
                let expected_after_write = match outcome {
                    WriteOutcome::Ok | WriteOutcome::Lost => baseline,
                    WriteOutcome::Fail => SpeedLimit {
                        bytes: target,
                        enabled: true,
                    },
                };
                assert_eq!(
                    after_write, expected_after_write,
                    "{label}: restore write outcome"
                );
                assert!(
                    fixture.state().await.is_some(),
                    "{label}: ledger must survive the restore request"
                );
                if matches!(outcome, WriteOutcome::Ok) {
                    let status = fixture.service.status().await.expect("status");
                    let downloader = status
                        .downloaders
                        .iter()
                        .find(|entry| entry.downloader_id == fixture.downloader_id)
                        .expect("downloader status");
                    assert_eq!(
                        downloader.upload.applied_limit_bytes, None,
                        "{label}: restored has no applied limit"
                    );
                }
                let (bytes, enabled) = match readback {
                    Readback::Original => (baseline.bytes, baseline.enabled),
                    Readback::Old => (target, true),
                    Readback::UserNew => (USER_NEW.bytes, USER_NEW.enabled),
                };
                fixture.mock.set_upload(bytes, enabled);
                fixture.mock.set_write_outcome(WriteOutcome::Ok);
                let writes_before = fixture.mock.writes();
                let restarted = fixture.restart();
                restarted.tick().await.expect("next check");
                let writes_after = fixture.mock.writes();
                match readback {
                    Readback::Original => {
                        assert_eq!(
                            fixture.mock.upload(),
                            baseline,
                            "{label}: original readback stays"
                        );
                        assert_eq!(
                            writes_after, writes_before,
                            "{label}: confirmed restore must not write"
                        );
                        assert!(
                            fixture.state().await.is_none(),
                            "{label}: confirmed restore clears the ledger"
                        );
                    }
                    Readback::Old => {
                        assert_eq!(
                            fixture.mock.upload(),
                            baseline,
                            "{label}: stale old limit is restored again"
                        );
                        assert_eq!(
                            writes_after,
                            writes_before + 1,
                            "{label}: stale readback rewrites the baseline"
                        );
                        let stored = fixture.state().await.expect("retry ledger kept");
                        assert!(
                            stored.ledgers[0].is_occupied(),
                            "{label}: retry ledger remains occupied"
                        );
                        assert_eq!(
                            stored.ledgers[0].written,
                            vec![target],
                            "{label}: retry keeps our written target"
                        );
                    }
                    Readback::UserNew => {
                        assert_eq!(
                            fixture.mock.upload(),
                            USER_NEW,
                            "{label}: user value is left untouched"
                        );
                        assert_eq!(
                            writes_after, writes_before,
                            "{label}: user change must not be overwritten"
                        );
                        assert!(
                            fixture.state().await.is_none(),
                            "{label}: user change releases the ledger"
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn equivalent_transmission_rpc_urls_share_one_write_and_keep_full_total() {
    let (harness, mock, downloader_id, tracker, service) = setup_transmission(
        "transmission-rpc-dedupe",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 0,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 0,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 0,
            "alt-speed-enabled": false,
            "utp-enabled": true
        }),
    )
    .await;
    let base_url = harness
        .downloaders
        .get_by_id(downloader_id)
        .await
        .expect("downloader read")
        .expect("downloader exists")
        .base_url;
    harness
        .downloaders
        .create(&NewDownloader {
            name: "tr-mock-rpc".to_owned(),
            kind: DownloaderKind::Transmission,
            base_url: format!("{}/transmission/rpc", base_url.trim_end_matches('/')),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("second downloader creates");
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    service.tick().await.expect("apply WAN");
    let state = mock.state();
    assert_eq!(
        state.session["speed-limit-up"],
        json!(8739),
        "equivalent Transmission RPC URLs must not split the upload total"
    );
    assert_eq!(
        state.set_arguments.len(),
        1,
        "equivalent Transmission RPC URLs must dedupe to one write"
    );
}

#[tokio::test]
async fn transmission_zero_means_stopped_and_is_never_raised() {
    for (regular_up, alt_up) in [(0, 20_000), (20_000, 0)] {
        let (_harness, mock, _id, tracker, service) = setup_transmission(
            &format!("tr-zero-{regular_up}-{alt_up}"),
            json!({
                "version": "4.0.6",
                "speed-limit-up": regular_up,
                "speed-limit-up-enabled": true,
                "speed-limit-down": 0,
                "speed-limit-down-enabled": false,
                "alt-speed-up": alt_up,
                "alt-speed-down": 0,
                "utp-enabled": true,
                "alt-speed-enabled": false
            }),
        )
        .await;
        service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
        service.tick().await.expect("apply WAN");
        {
            let state = mock.state();
            assert_eq!(
                state.session["speed-limit-up-enabled"],
                json!(true),
                "regular enabled flag must stay enabled"
            );
            if regular_up == 0 {
                assert_eq!(
                    state.session["speed-limit-up"],
                    json!(0),
                    "Transmission regular 0 (stop) must not be raised"
                );
                assert_eq!(state.session["alt-speed-up"], json!(8739));
            } else {
                assert_eq!(state.session["alt-speed-up"], json!(0));
                assert_eq!(
                    state.session["speed-limit-up"],
                    json!(8739),
                    "Transmission alt 0 (stop) must not be raised"
                );
            }
            assert_eq!(state.set_arguments.len(), 1);
            assert!(
                state
                    .set_arguments
                    .iter()
                    .all(|arguments| !arguments.to_string().contains("alt-speed-enabled"))
            );
        }
        tracker.clear();
        service.restore_all().await.expect("restore");
        let state = mock.state();
        assert_eq!(state.session["speed-limit-up"], json!(regular_up));
        assert_eq!(state.session["alt-speed-up"], json!(alt_up));
        assert_eq!(state.session["speed-limit-up-enabled"], json!(true));
    }
}

#[tokio::test]
async fn transmission_disabled_presets_survive_wan_apply_and_restore() {
    let (harness, mock, downloader_id, tracker, service) = setup_transmission(
        "transmission-presets",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 500,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 800,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 100,
            "alt-speed-down": 200,
            "utp-enabled": true,
            "alt-speed-enabled": false
        }),
    )
    .await;
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    service.tick().await.expect("apply WAN");
    {
        let state = mock.state();
        assert_eq!(state.set_arguments.len(), 1);
        assert_eq!(
            state.set_arguments[0],
            json!({
                "speed-limit-up-enabled": true,
                "speed-limit-up": 8739
            })
        );
        assert_eq!(state.session["speed-limit-up"], json!(8739));
        assert_eq!(state.session["speed-limit-up-enabled"], json!(true));
        assert_eq!(state.session["speed-limit-down"], json!(800));
        assert_eq!(state.session["speed-limit-down-enabled"], json!(false));
    }
    let stored = PlaybackThrottleRepo::new(harness.db.pool().clone())
        .get_state(downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert_eq!(
        stored.ledgers[0].baseline.map(|limit| limit.bytes),
        Some(500_000)
    );
    assert_eq!(
        stored.ledgers[0].baseline.map(|limit| limit.enabled),
        Some(false)
    );
    assert_eq!(stored.ledgers[0].written.last(), Some(&8_739_000));

    tracker.clear();
    service.restore_all().await.expect("restore");
    {
        let state = mock.state();
        assert_eq!(state.set_arguments.len(), 2);
        assert_eq!(
            state.set_arguments[1],
            json!({
                "speed-limit-up-enabled": false,
                "speed-limit-up": 500
            })
        );
        assert_eq!(state.session["speed-limit-up"], json!(500));
        assert_eq!(state.session["speed-limit-up-enabled"], json!(false));
        assert_eq!(state.session["speed-limit-down"], json!(800));
        assert_eq!(state.session["speed-limit-down-enabled"], json!(false));
        assert!(
            state
                .set_arguments
                .iter()
                .all(|arguments| !arguments.to_string().contains("alt-speed-enabled"))
        );
    }
    let stored = PlaybackThrottleRepo::new(harness.db.pool().clone())
        .get_state(downloader_id)
        .await
        .expect("state")
        .expect("restore pending");
    assert!(stored.ledgers[0].is_occupied());
    wait_check().await;
    service.tick().await.expect("confirm restore");
    assert!(
        PlaybackThrottleRepo::new(harness.db.pool().clone())
            .get_state(downloader_id)
            .await
            .expect("state")
            .is_none()
    );
    assert_eq!(mock.state().set_arguments.len(), 2);
}

#[tokio::test]
async fn transmission_unchecking_limit_preserves_preset_and_switch() {
    for (label, preset_enabled, reenable) in [
        ("preset-off-reenable", false, true),
        ("preset-on-reenable", true, true),
        ("preset-off-end-off", false, false),
        ("preset-on-end-off", true, false),
    ] {
        let (harness, mock, _downloader_id, tracker, service) = setup_transmission(
            &format!("tr-uncheck-{label}"),
            json!({
                "version": "4.0.6",
                "speed-limit-up": 100,
                "speed-limit-up-enabled": preset_enabled,
                "speed-limit-down": 0,
                "speed-limit-down-enabled": false,
                "alt-speed-up": 0,
                "alt-speed-down": 0,
                "utp-enabled": true,
                "alt-speed-enabled": false
            }),
        )
        .await;
        service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
        service.tick().await.expect("apply WAN");
        let expected_initial = if preset_enabled { 100 } else { 8739 };
        {
            let state = mock.state();
            assert_eq!(
                state.session["speed-limit-up"],
                json!(expected_initial),
                "{label}: initial applied value"
            );
            assert_eq!(
                state.session["speed-limit-up-enabled"],
                json!(true),
                "{label}: initial enabled flag"
            );
        }
        let writes_before_uncheck = mock.state().set_arguments.len();
        sqlx::query(
            "CREATE TRIGGER throttle_state_no_update BEFORE UPDATE ON playback_throttle_state \
             BEGIN SELECT RAISE(ABORT, 'held direction must not rewrite state'); END",
        )
        .execute(harness.db.pool())
        .await
        .expect("trigger");
        // 用户在 Transmission 里取消勾选：只把开关关掉，数值保持当前值。
        mock.state().session["speed-limit-up-enabled"] = json!(false);
        wait_check().await;
        service.tick().await.expect("mid-playback check");
        {
            let state = mock.state();
            assert_eq!(
                state.session["speed-limit-up"],
                json!(expected_initial),
                "{label}: unchecked value must stay unchanged"
            );
            assert_eq!(
                state.session["speed-limit-up-enabled"],
                json!(false),
                "{label}: unchecked switch must not be turned back on"
            );
            assert_eq!(
                state.set_arguments.len(),
                writes_before_uncheck,
                "{label}: unchecked direction must not write"
            );
        }
        let status = service.status().await.expect("status while held");
        let upload = &status.downloaders[0].upload;
        assert_eq!(
            upload.baseline_limit_enabled,
            Some(preset_enabled),
            "{label}: baseline switch must stay unchanged"
        );
        assert_eq!(
            upload.applied_limit_bytes,
            Some(if preset_enabled { 100_000 } else { 8_739_000 }),
            "{label}: applied value stays recorded while held"
        );
        assert_eq!(
            upload.verification_ok, None,
            "{label}: held direction must not report verified"
        );
        assert_eq!(
            upload.diagnostic.as_deref(),
            Some("limit_disabled"),
            "{label}: held direction must report user-disabled diagnostic"
        );
        if reenable {
            mock.state().session["speed-limit-up-enabled"] = json!(true);
            wait_check().await;
            service.tick().await.expect("re-enabled check");
            {
                let state = mock.state();
                assert_eq!(
                    state.session["speed-limit-up"],
                    json!(expected_initial),
                    "{label}: re-enabled value continues at original target"
                );
                assert_eq!(
                    state.session["speed-limit-up-enabled"],
                    json!(true),
                    "{label}: re-enabled switch stays on"
                );
                assert_eq!(
                    state.set_arguments.len(),
                    writes_before_uncheck,
                    "{label}: re-enable needs no write"
                );
            }
        }
        sqlx::query("DROP TRIGGER throttle_state_no_update")
            .execute(harness.db.pool())
            .await
            .expect("drop trigger");
        tracker.clear();
        service.restore_all().await.expect("restore");
        {
            let state = mock.state();
            assert_eq!(
                state.session["speed-limit-up"],
                json!(100),
                "{label}: original preset value must be restored"
            );
            assert_eq!(
                state.session["speed-limit-up-enabled"],
                json!(reenable && preset_enabled),
                "{label}: final switch follows baseline unless kept off"
            );
            assert_eq!(
                state.session["speed-limit-down"],
                json!(0),
                "{label}: other value"
            );
            assert_eq!(
                state.session["speed-limit-down-enabled"],
                json!(false),
                "{label}: other switch"
            );
        }
    }
}

#[tokio::test]
async fn transmission_unchecking_zero_or_enabled_zero_baseline_lets_go() {
    for (label, preset, preset_enabled) in [
        ("uncheck-and-zero", 100, false),
        ("enabled-zero-baseline", 0, true),
    ] {
        let (harness, mock, downloader_id, tracker, service) = setup_transmission(
            &format!("tr-zero-{label}"),
            json!({
                "version": "4.0.6",
                "speed-limit-up": preset,
                "speed-limit-up-enabled": preset_enabled,
                "speed-limit-down": 0,
                "speed-limit-down-enabled": false,
                "alt-speed-up": 0,
                "alt-speed-down": 0,
                "utp-enabled": true,
                "alt-speed-enabled": false
            }),
        )
        .await;
        service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
        service.tick().await.expect("apply WAN");
        let writes_before = mock.state().set_arguments.len();
        {
            let mut state = mock.state();
            state.session["speed-limit-up-enabled"] = json!(false);
            state.session["speed-limit-up"] = json!(0);
        }
        wait_check().await;
        service.tick().await.expect("held direction tick");
        {
            let state = mock.state();
            assert_eq!(
                state.session["speed-limit-up"],
                json!(0),
                "{label}: user zero must stay"
            );
            assert_eq!(
                state.session["speed-limit-up-enabled"],
                json!(false),
                "{label}: switch must stay off"
            );
            assert_eq!(
                state.set_arguments.len(),
                writes_before,
                "{label}: held direction must not write"
            );
        }
        tracker.clear();
        service.restore_all().await.expect("restore");
        {
            let state = mock.state();
            assert_eq!(
                state.session["speed-limit-up"],
                json!(0),
                "{label}: final zero must stay"
            );
            assert_eq!(
                state.session["speed-limit-up-enabled"],
                json!(false),
                "{label}: final switch must stay off"
            );
            assert_eq!(
                state.set_arguments.len(),
                writes_before,
                "{label}: release must not write"
            );
        }
        assert!(
            PlaybackThrottleRepo::new(harness.db.pool().clone())
                .get_state(downloader_id)
                .await
                .expect("state")
                .is_some(),
            "{label}: release waits for the next check"
        );
        wait_check().await;
        service.tick().await.expect("confirm release");
        assert!(
            PlaybackThrottleRepo::new(harness.db.pool().clone())
                .get_state(downloader_id)
                .await
                .expect("state")
                .is_none(),
            "{label}: ledger must be cleared after readback"
        );
    }
}

#[tokio::test]
async fn transmission_pending_write_with_disabled_preset_equal_to_target_retries() {
    let (harness, mock, downloader_id, tracker, service) = setup_transmission(
        "tr-pending-equal",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 8739,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 0,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 0,
            "utp-enabled": true,
            "alt-speed-enabled": false
        }),
    )
    .await;
    let repo = PlaybackThrottleRepo::new(harness.db.pool().clone());
    let mut state = PlaybackThrottleState::new(downloader_id);
    state.ledgers[0] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 8_739_000,
            enabled: false,
        }),
        written: vec![8_739_000],
    };
    repo.save_state(&state).await.expect("seed pending ledger");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    {
        let state = mock.state();
        assert_eq!(state.session["speed-limit-up"], json!(8739));
        assert_eq!(
            state.session["speed-limit-up-enabled"],
            json!(true),
            "pending write must retry even when the original off value equals the target"
        );
    }
    let stored = repo
        .get_state(downloader_id)
        .await
        .expect("state")
        .expect("state row");
    assert_eq!(
        stored.ledgers[0].baseline,
        Some(SpeedLimit {
            bytes: 8_739_000,
            enabled: false
        })
    );
    assert_eq!(stored.ledgers[0].written.last(), Some(&8_739_000));
}

type LogEntry = (std::thread::ThreadId, tracing::Level, String);
type LogStore = Arc<Mutex<Vec<LogEntry>>>;

struct CaptureLogs {
    logs: LogStore,
}

impl tracing::Subscriber for CaptureLogs {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct MessageVisitor(String);
        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.logs.lock().expect("logs lock").push((
            std::thread::current().id(),
            *event.metadata().level(),
            visitor.0,
        ));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

static GLOBAL_LOGS: std::sync::OnceLock<LogStore> = std::sync::OnceLock::new();

fn install_global_logs() -> LogStore {
    GLOBAL_LOGS
        .get_or_init(|| {
            let logs = Arc::new(Mutex::new(Vec::new()));
            let _ = tracing::subscriber::set_global_default(CaptureLogs {
                logs: Arc::clone(&logs),
            });
            logs
        })
        .clone()
}

#[test]
fn offline_downloader_warns_only_on_first_failure() {
    let logs = install_global_logs();
    let thread = std::thread::current().id();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let fixture = setup_with_interval("offline-warn", Duration::from_millis(50), 0, 0).await;
        fixture.mock.state().fail_transfer_info = true;
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("first failure");
        fixture.service.tick().await.expect("immediate skip");
        tokio::time::sleep(Duration::from_millis(70)).await;
        fixture.service.tick().await.expect("second failure");
        let warn_count = logs
            .lock()
            .expect("logs lock")
            .iter()
            .filter(|(event_thread, level, message)| {
                *event_thread == thread
                    && *level == tracing::Level::WARN
                    && message.contains("playback throttle downloader failed")
            })
            .count();
        assert_eq!(warn_count, 1, "only the first failure must warn");
    });
}

async fn add_qb_downloader(harness: &Harness, mock: QbMock, name: &str) -> (i64, SocketAddr) {
    let addr = spawn_qb_mock(mock).await;
    let id = harness
        .downloaders
        .create(&NewDownloader {
            name: name.to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: format!("http://{addr}"),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("downloader creates")
        .id;
    (id, addr)
}

async fn add_qb_downloader_at(harness: &Harness, base_url: &str, name: &str) -> i64 {
    harness
        .downloaders
        .create(&NewDownloader {
            name: name.to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: base_url.to_owned(),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("downloader creates")
        .id
}

async fn all_states(harness: &Harness) -> Vec<PlaybackThrottleState> {
    PlaybackThrottleRepo::new(harness.db.pool().clone())
        .list_states()
        .await
        .expect("states")
}

async fn seed_corrupt_ledger(fixture: &Fixture) {
    sqlx::query(
        "INSERT INTO playback_throttle_state (downloader_id, ledger_json, endpoint) \
         VALUES (?, 'not-json', '')",
    )
    .bind(fixture.downloader_id)
    .execute(fixture.harness.db.pool())
    .await
    .expect("seed corrupt ledger");
}

fn transfer_info_reads(fixture: &Fixture) -> usize {
    fixture
        .mock
        .requests()
        .iter()
        .filter(|request| request.as_str() == "GET /api/v2/transfer/info")
        .count()
}

async fn fail_into_backoff(fixture: &Fixture) {
    wan_session(fixture, 8_000_000);
    fixture.mock.state().fail_transfer_info = true;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    for delay in [40, 80, 160, 320] {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        fixture.service.tick().await.expect("failing reconcile");
    }
    fixture.mock.state().fail_transfer_info = false;
}

fn trip_circuit(fixture: &Fixture) {
    let state = fixture
        .harness
        .http
        .downloader_controls()
        .state(&fixture.record);
    for _ in 0..5 {
        state.breaker.record_failure();
    }
    assert_eq!(
        state.breaker.state(),
        CircuitState::Open,
        "five consecutive failures must open the circuit"
    );
}

async fn fail_into_open_circuit(fixture: &Fixture) {
    fixture.mock.state().fail_transfer_info = true;
    for _ in 0..5 {
        let entries = fixture
            .service
            .preflight(Some(vec![fixture.downloader_id]))
            .await
            .expect("preflight");
        assert!(!entries[0].ok);
    }
    assert_eq!(
        fixture
            .harness
            .http
            .downloader_controls()
            .state(&fixture.record)
            .breaker
            .state(),
        CircuitState::Open,
        "five failing preflights must open the circuit"
    );
    fixture.mock.state().fail_transfer_info = false;
}

async fn assert_update_clears_backoff(fixture: &Fixture, patch: DownloaderPatch) {
    let reads_before = transfer_info_reads(fixture);
    fixture
        .service
        .update_downloader(fixture.downloader_id, &patch)
        .await
        .expect("update")
        .expect("downloader exists");
    fixture.service.tick().await.expect("immediate retry");
    assert_eq!(
        transfer_info_reads(fixture),
        reads_before + 1,
        "update must clear stale backoff and retry immediately"
    );
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

async fn update_downloader_address(
    fixture: &Fixture,
    base_url: String,
) -> Option<DownloaderRecord> {
    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                base_url: Some(base_url),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update");
    fixture.service.tick().await.expect("tick after update");
    updated
}

#[tokio::test]
async fn power_loss_after_target_clear_keeps_ownership_and_restores() {
    let fixture = setup().await;
    let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
    let mut state = PlaybackThrottleState::new(fixture.downloader_id);
    state.ledgers[0] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 0,
            enabled: false,
        }),
        written: vec![TARGET_UP],
    };
    repo.save_state(&state).await.expect("save state");
    fixture.mock.state().regular_up = TARGET_UP;
    fixture.mock.state().fail_set_preferences = true;
    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("release attempt");
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(
        stored.ledgers[0].written,
        vec![TARGET_UP],
        "release must remember the value it still owns"
    );
    fixture.mock.state().fail_set_preferences = false;
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn timeout_after_t2_then_t3_does_not_treat_t2_as_user_value() {
    let fixture = setup().await;
    let t2 = TARGET_UP + 1024;
    let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
    let mut state = PlaybackThrottleState::new(fixture.downloader_id);
    state.ledgers[0] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 0,
            enabled: false,
        }),
        written: vec![TARGET_UP, t2],
    };
    repo.save_state(&state).await.expect("save state");
    fixture.mock.state().regular_up = t2;
    fixture.mock.state().fail_set_preferences = true;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("T3 write fails");
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(
        stored.ledgers[0].written.last(),
        Some(&TARGET_UP),
        "T3 was written ahead of the failed request"
    );
    fixture.mock.state().fail_set_preferences = false;
    fixture.tracker.clear();
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_eq!(fixture.mock.state().regular_up, 0);
}

#[tokio::test]
async fn backoff_starts_when_reconcile_finishes() {
    let fixture = setup_with_interval("finish-backoff", Duration::from_millis(50), 0, 0).await;
    fixture.mock.state().delay_transfer_ms = 150;
    fixture.mock.state().fail_transfer_info = true;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("slow failure");
    let before = fixture
        .mock
        .requests()
        .iter()
        .filter(|request| request.as_str() == "GET /api/v2/transfer/info")
        .count();
    fixture.service.tick().await.expect("immediate skip");
    let after = fixture
        .mock
        .requests()
        .iter()
        .filter(|request| request.as_str() == "GET /api/v2/transfer/info")
        .count();
    assert_eq!(before, after, "backoff must count from completion");
}

#[tokio::test]
async fn hanging_downloader_does_not_block_other_downloader() {
    let fixture = setup_with_interval("concurrent", Duration::from_millis(50), 0, 0).await;
    let slow_a = QbMock::new(0, 0);
    slow_a.gate.hold.store(true, Ordering::SeqCst);
    add_qb_downloader(&fixture.harness, slow_a.clone(), "slow-a").await;
    let slow_b = QbMock::new(0, 0);
    slow_b.gate.hold.store(true, Ordering::SeqCst);
    add_qb_downloader(&fixture.harness, slow_b.clone(), "slow-b").await;
    let fast = QbMock::new(0, 0);
    add_qb_downloader(&fixture.harness, fast.clone(), "fast").await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    let service = fixture.service.clone();
    let task = tokio::spawn(async move { service.tick().await });
    tokio::time::timeout(Duration::from_secs(2), slow_a.gate.started.notified())
        .await
        .expect("slow-a request starts");
    tokio::time::timeout(Duration::from_secs(2), slow_b.gate.started.notified())
        .await
        .expect("slow-b request starts while slow-a is held");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if fast.state().regular_up == 2_184_192 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fast downloader must be limited before slow ones finish");
    slow_a.gate.release.notify_one();
    slow_b.gate.release.notify_one();
    task.await.expect("join").expect("tick");
    assert_eq!(slow_a.state().regular_up, 2_184_192);
    assert_eq!(slow_b.state().regular_up, 2_184_192);
}

#[tokio::test]
async fn disabled_offline_backoff_does_not_retry_every_tick() {
    let fixture = setup_with_interval("disabled-backoff", Duration::from_millis(100), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.mock.state().fail_transfer_info = true;
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(false),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("disable");
    let requests = fixture.mock.requests().len();
    fixture.service.tick().await.expect("tick disabled 1");
    fixture.service.tick().await.expect("tick disabled 2");
    assert_eq!(fixture.mock.requests().len(), requests);
}

#[tokio::test]
async fn startup_recovery_failure_gets_second_chance_on_tick() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.tracker.clear();
    fixture.mock.state().fail_transfer_info = true;
    let restarted = restart_service(&fixture);
    restarted
        .tick()
        .await
        .expect("first recovery attempt records failure");
    assert!(repo_state(&fixture).await.is_some());
    fixture.mock.state().fail_transfer_info = false;
    wait_check().await;
    restarted.tick().await.expect("second recovery attempt");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn status_config_load_failure_is_not_reported_as_disabled() {
    let fixture = setup().await;
    sqlx::query("DROP TABLE playback_throttle_config")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop config");
    assert!(fixture.service.status().await.is_err());
}

#[tokio::test]
async fn manual_release_survives_config_change_until_feature_toggled_off() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.service.restore_all().await.expect("manual release");
    assert_eq!(fixture.mock.state().regular_up, 0);
    fixture
        .service
        .update_config(enabled_config(12_000, 256))
        .await
        .expect("config change");
    wait_check().await;
    fixture.service.tick().await.expect("still released");
    assert_eq!(fixture.mock.state().regular_up, 0);
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(false),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("disable");
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("re-enable");
    fixture.service.tick().await.expect("new round applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[tokio::test]
async fn restore_while_disabled_applies_immediately_when_reenabled() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);

    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(false),
            ..enabled_config(10_000, 256)
        })
        .await
        .expect("disable");
    assert_eq!(fixture.mock.state().regular_up, 0);

    fixture
        .service
        .restore_all()
        .await
        .expect("restore while disabled");
    assert_eq!(fixture.mock.state().regular_up, 0);

    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("re-enable");
    assert_eq!(
        fixture.mock.state().regular_up,
        TARGET_UP,
        "manual release taken while disabled must not survive re-enable"
    );
}

#[tokio::test]
async fn release_never_limits_when_playback_starts_during_config_load() {
    for shutdown in [false, true] {
        let label = if shutdown { "shutdown" } else { "manual" };
        let fixture = setup_with_interval(label, Duration::from_millis(40), 0, 0).await;
        PlaybackThrottleRepo::new(fixture.harness.db.pool().clone())
            .update_config(&enabled_config(10_000, 256))
            .await
            .expect("seed enabled config");
        let held = fixture.harness.db.pool().acquire().await.expect("hold db");
        let service = fixture.service.clone();
        let release = tokio::spawn(async move {
            if shutdown {
                service.shutdown().await;
                true
            } else {
                service.restore_all().await.is_ok()
            }
        });
        tokio::task::yield_now().await;
        wan_session(&fixture, 8_000_000);
        drop(held);
        assert!(
            release.await.expect("join"),
            "{label}: release must succeed"
        );
        assert_eq!(
            fixture.mock.state().regular_up,
            0,
            "{label}: release must not limit playback that started while config was loading"
        );
        assert!(
            repo_state(&fixture).await.is_none(),
            "{label}: release must not leave a ledger"
        );
    }
}

#[tokio::test]
async fn delete_downloader_releases_inside_service_lock() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let controls = fixture.harness.http.downloader_controls();
    let control = controls.state(&fixture.record);
    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete")
    );
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert!(repo_state(&fixture).await.is_none());
    assert!(
        !Arc::ptr_eq(&control, &controls.state(&fixture.record)),
        "deleting a downloader must drop its login session"
    );
}

#[tokio::test]
async fn restore_countdown_tracks_each_direction_independently() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(both_config())
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    lan_session(&fixture);
    fixture.service.tick().await.expect("apply both");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().regular_dl, 500 * 1024);
    assert_eq!(
        fixture
            .service
            .status()
            .await
            .expect("status")
            .restore_pending_secs,
        None,
        "both directions playing must not report a restore countdown"
    );

    fixture.tracker.end("wan");
    fixture.service.tick().await.expect("wan ends");
    assert!(
        fixture
            .service
            .status()
            .await
            .expect("status")
            .restore_pending_secs
            .is_some(),
        "upload direction must still count down while LAN playback continues"
    );
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().regular_dl, 500 * 1024);

    tokio::time::sleep(Duration::from_millis(5_200)).await;
    fixture
        .service
        .tick()
        .await
        .expect("upload restores while LAN plays");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(
        fixture.mock.state().regular_dl,
        500 * 1024,
        "download direction must stay limited while LAN playback continues"
    );
    assert_eq!(
        fixture
            .service
            .status()
            .await
            .expect("status")
            .restore_pending_secs,
        None
    );
}

#[tokio::test]
async fn download_only_cooldown_restores_download_without_touching_upload() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(both_config())
        .await
        .expect("enable");
    lan_session(&fixture);
    fixture.service.tick().await.expect("apply download");
    assert_eq!(fixture.mock.state().regular_dl, 500 * 1024);
    assert_eq!(fixture.mock.state().regular_up, 0);
    fixture.tracker.clear();
    fixture.service.tick().await.expect("cooldown start");
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    fixture.service.tick().await.expect("restore download");
    assert_eq!(fixture.mock.state().regular_dl, 0);
    assert_eq!(fixture.mock.state().regular_up, 0);
}

#[tokio::test]
async fn verification_waits_for_average_speed_then_reports_and_recovers() {
    let interval = Duration::from_millis(100);
    let fixture = setup_with_interval("verification-settle", interval, 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.state().up_speed = TARGET_UP * 2;
    fixture.service.tick().await.expect("apply");
    let status = fixture.service.status().await.expect("status");
    let upload = &status.downloaders[0].upload;
    assert_eq!(upload.observed_bps, Some((TARGET_UP * 2) as i64));
    assert_eq!(
        (upload.verification_ok, upload.diagnostic.as_deref()),
        (None, None)
    );
    // 刚写入：只显示速度，不下结论；目标不变的复查也不会重新计时。
    for expected in [
        (None, None),
        (Some(false), Some("throughput_exceeds_limit")),
    ] {
        tokio::time::sleep(if expected.0.is_none() {
            interval
        } else {
            interval * 4
        })
        .await;
        fixture.service.tick().await.expect("verify");
        let upload = &fixture.service.status().await.expect("status").downloaders[0].upload;
        assert_eq!(upload.observed_bps, Some((TARGET_UP * 2) as i64));
        assert_eq!(
            (upload.verification_ok, upload.diagnostic.as_deref()),
            expected
        );
    }
    fixture.mock.state().up_speed = 100_000;
    tokio::time::sleep(interval).await;
    fixture.service.tick().await.expect("verify ok");
    let status = fixture.service.status().await.expect("status");
    assert_eq!(status.downloaders[0].upload.verification_ok, Some(true));
    assert_eq!(status.downloaders[0].upload.diagnostic, None);
}

#[tokio::test]
async fn status_tracks_alt_mode_after_failed_limit_write() {
    let fixture = setup_with_interval(
        "alt-mode-failed-write",
        Duration::from_millis(40),
        0,
        20_000 * 1024,
    )
    .await;
    fixture.mock.state().alt_speed = true;
    fixture.mock.state().fail_set_preferences = true;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("record failed write");
    let status = fixture.service.status().await.expect("status");
    assert_eq!(
        status.downloaders[0].upload.baseline_limit_bytes,
        Some((20_000 * 1024) as i64),
        "alt mode must be visible even when the limit write fails"
    );
}

#[tokio::test]
async fn inactive_mode_change_keeps_active_mode_diagnostic() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.state().up_speed = TARGET_UP * 2;
    fixture.service.tick().await.expect("apply");
    tokio::time::sleep(Duration::from_millis(180)).await;
    fixture.service.tick().await.expect("diagnose");
    assert_eq!(
        fixture.service.status().await.expect("status").downloaders[0]
            .upload
            .diagnostic
            .as_deref(),
        Some("throughput_exceeds_limit")
    );
    wait_check().await;
    fixture.mock.state().alt_up = 20_000 * 1024;
    fixture.service.tick().await.expect("write inactive mode");
    let status = fixture.service.status().await.expect("status");
    assert_eq!(
        status.downloaders[0].upload.diagnostic.as_deref(),
        Some("throughput_exceeds_limit"),
        "changing the inactive mode must not clear the active diagnostic"
    );
}

#[tokio::test]
async fn release_never_confirms_restore_for_a_delayed_write() {
    for entry in ["shutdown", "restore"] {
        let fixture = setup_with_interval(
            &format!("delayed-write-{entry}"),
            Duration::from_millis(40),
            0,
            0,
        )
        .await;
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("apply");
        assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
        // 写入已发出但下载器还没处理：释放时读回旧原值。
        {
            let mut state = fixture.mock.state();
            state.regular_up = 0;
            state.alt_up = 0;
        }
        fixture.tracker.clear();
        if entry == "shutdown" {
            fixture.service.shutdown().await;
        } else {
            fixture.service.restore_all().await.expect("manual restore");
        }
        let pending = repo_state(&fixture)
            .await
            .expect("release readback must not confirm restore");
        assert!(pending.ledgers[0].is_occupied());
        // 被中断/在途的写入随后生效。
        {
            let mut state = fixture.mock.state();
            state.regular_up = TARGET_UP;
            state.alt_up = TARGET_UP;
        }
        let restarted = restart_service(&fixture);
        restarted.tick().await.expect("restore on next start");
        assert_four(&fixture, 0, 0, 0, 0);
        assert!(
            repo_state(&fixture).await.is_some(),
            "ledger waits for readback after the restore write"
        );
        confirm_restore_service(&restarted).await;
        assert!(repo_state(&fixture).await.is_none());
    }
}

#[tokio::test]
async fn shutdown_ledger_clears_on_next_start_for_every_idle_case() {
    for case in [
        "user_changed",
        "never_played",
        "disabled_feature",
        "disabled_downloader",
        "deleted_downloader",
    ] {
        let fixture = setup_with_interval(
            &format!("shutdown-clean-{case}"),
            Duration::from_millis(40),
            0,
            0,
        )
        .await;
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("apply");
        fixture.tracker.clear();
        fixture.service.shutdown().await;
        let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
        assert!(
            repo_state(&fixture).await.is_some(),
            "{case}: ledger survives shutdown"
        );
        match case {
            "user_changed" => fixture.mock.state().regular_up = 2_000_000,
            "disabled_feature" => {
                repo.update_config(&PlaybackThrottleConfigPatch {
                    enabled: Some(false),
                    ..PlaybackThrottleConfigPatch::default()
                })
                .await
                .expect("disable feature");
            }
            "disabled_downloader" => {
                fixture
                    .harness
                    .downloaders
                    .update(
                        fixture.downloader_id,
                        &DownloaderPatch {
                            is_active: Some(false),
                            ..DownloaderPatch::default()
                        },
                        false,
                    )
                    .await
                    .expect("disable downloader");
            }
            "deleted_downloader" => {
                fixture
                    .harness
                    .downloaders
                    .delete(fixture.downloader_id)
                    .await
                    .expect("delete downloader");
            }
            _ => {}
        }
        let restarted = restart_service(&fixture);
        restarted.tick().await.expect("cleanup on next start");
        assert!(
            all_states(&fixture.harness).await.is_empty(),
            "{case}: ledger must clear itself"
        );
        if case == "user_changed" {
            assert_eq!(fixture.mock.state().regular_up, 2_000_000);
        }
        let requests = fixture.mock.requests().len();
        restarted.tick().await.expect("idle tick");
        assert_eq!(
            fixture.mock.requests().len(),
            requests,
            "{case}: idle must not contact the downloader"
        );
    }
}

#[tokio::test]
async fn early_recheck_does_not_confirm_restore() {
    for entry in ["config", "restore"] {
        let fixture = setup_with_interval(
            &format!("early-confirm-{entry}"),
            Duration::from_millis(40),
            0,
            0,
        )
        .await;
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("apply");
        fixture.tracker.clear();
        fixture.service.restore_all().await.expect("restore");
        assert_eq!(fixture.mock.state().regular_up, 0);
        if entry == "config" {
            fixture
                .service
                .update_config(enabled_config(12_000, 256))
                .await
                .expect("save config");
        } else {
            fixture.service.restore_all().await.expect("second restore");
        }
        assert!(
            repo_state(&fixture).await.is_some(),
            "{entry}: early recheck must not confirm restore"
        );
        confirm_restore(&fixture).await;
        assert!(
            repo_state(&fixture).await.is_none(),
            "{entry}: later check confirms"
        );
    }
}

#[tokio::test]
async fn shutdown_restores_limit_and_keeps_ledger() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    fixture.service.start();
    fixture.tracker.clear();
    fixture.service.shutdown().await;
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("ledger kept");
    assert!(pending.ledgers[0].is_occupied());
    wan_session(&fixture, 8_000_000);
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "the background check must not limit again after shutdown"
    );
}

#[tokio::test]
async fn shutdown_restore_failure_keeps_ledger_for_next_start() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.mock.state().fail_set_preferences = true;
    fixture.service.shutdown().await;
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let pending = repo_state(&fixture).await.expect("ledger kept");
    assert!(pending.ledgers[0].is_occupied());
    fixture.mock.state().fail_set_preferences = false;
    fixture.tracker.clear();
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_eq!(fixture.mock.state().regular_up, 0);
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn shutdown_restore_timeout_is_bounded_and_keeps_ledger() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture
        .harness
        .downloaders
        .update(
            fixture.downloader_id,
            &DownloaderPatch {
                timeout_secs: Some(60),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("downloader timeout update");
    fixture.mock.gate.hold.store(true, Ordering::SeqCst);
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(7), fixture.service.shutdown())
        .await
        .expect("shutdown restore must be bounded");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "shutdown restore must be bounded"
    );
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let pending = repo_state(&fixture).await.expect("ledger kept");
    assert!(pending.ledgers[0].is_occupied());
    fixture.mock.gate.release.notify_one();
}

#[tokio::test]
async fn shutdown_restores_others_while_a_check_hangs() {
    let fixture = setup().await;
    let offline = QbMock::new(0, 0);
    add_qb_downloader(&fixture.harness, offline.clone(), "offline").await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_ne!(fixture.mock.state().regular_up, 0);
    offline.gate.hold.store(true, Ordering::SeqCst);
    fixture.service.start();
    tokio::time::timeout(Duration::from_secs(5), offline.gate.started.notified())
        .await
        .expect("background check hangs on the offline downloader");
    fixture.service.shutdown().await;
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "a hanging check must not keep the other downloaders limited"
    );
}

#[tokio::test]
async fn shutdown_restores_healthy_downloader_while_update_config_hangs() {
    let fixture = setup().await;
    let offline = QbMock::new(0, 0);
    add_qb_downloader(&fixture.harness, offline.clone(), "offline").await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_ne!(fixture.mock.state().regular_up, 0);
    offline.gate.hold.store(true, Ordering::SeqCst);
    let service = fixture.service.clone();
    let update =
        tokio::spawn(async move { service.update_config(enabled_config(12_000, 256)).await });
    tokio::time::timeout(Duration::from_secs(5), offline.gate.started.notified())
        .await
        .expect("update_config must hang on the offline downloader");
    tokio::time::timeout(Duration::from_secs(7), fixture.service.shutdown())
        .await
        .expect("shutdown restore must be bounded");
    offline.gate.release.notify_one();
    let result = update.await.expect("update task");
    assert!(
        result.is_err(),
        "interrupted update must not report success: {result:?}"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "the healthy downloader must be restored while update_config is stuck"
    );
}

#[tokio::test]
async fn shutdown_rejects_update_config_queued_behind_restore() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    fixture.tracker.clear();
    fixture.mock.gate.hold.store(true, Ordering::SeqCst);
    let shutdown = tokio::spawn({
        let service = fixture.service.clone();
        async move {
            service.shutdown().await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), fixture.mock.gate.started.notified())
        .await
        .expect("shutdown restore must reach the downloader");
    let update = tokio::spawn({
        let service = fixture.service.clone();
        async move { service.update_config(enabled_config(12_000, 256)).await }
    });
    wan_session(&fixture, 8_000_000);
    fixture.mock.gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(7), shutdown)
        .await
        .expect("shutdown must be bounded")
        .expect("shutdown join");
    let result = update.await.expect("update task");
    assert!(
        result.is_err(),
        "an update queued behind shutdown must be rejected: {result:?}"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "an update queued behind shutdown must not limit again after restore"
    );
}

#[tokio::test]
async fn shutdown_interrupts_delete_and_address_change_without_losing_ledger() {
    let fixture = setup().await;
    let other = QbMock::new(0, 0);
    let (other_id, other_addr) = add_qb_downloader(&fixture.harness, other.clone(), "other").await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_ne!(fixture.mock.state().regular_up, 0);
    assert_ne!(other.state().regular_up, 0);
    fixture.mock.gate.hold.store(true, Ordering::SeqCst);
    let downloader_id = fixture.downloader_id;
    let service = fixture.service.clone();
    let delete = tokio::spawn(async move { service.delete_downloader(downloader_id).await });
    tokio::time::timeout(Duration::from_secs(5), fixture.mock.gate.started.notified())
        .await
        .expect("delete must hang while releasing the downloader");
    let service = fixture.service.clone();
    let update = tokio::spawn(async move {
        service
            .update_downloader(
                other_id,
                &DownloaderPatch {
                    base_url: Some(format!("http://{new_addr}")),
                    ..DownloaderPatch::default()
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(7), fixture.service.shutdown())
        .await
        .expect("shutdown must be bounded");
    fixture.mock.gate.release.notify_one();
    let deleted = delete.await.expect("delete task");
    assert!(
        deleted.is_err(),
        "interrupted delete must not report success: {deleted:?}"
    );
    let updated = update.await.expect("update task");
    assert!(
        updated.is_err(),
        "interrupted address change must not report success: {updated:?}"
    );
    assert!(
        fixture
            .harness
            .downloaders
            .get_by_id(fixture.downloader_id)
            .await
            .expect("get deleted")
            .is_some(),
        "interrupted delete must keep the record"
    );
    let record = fixture
        .harness
        .downloaders
        .get_by_id(other_id)
        .await
        .expect("get updated")
        .expect("other exists");
    assert_eq!(
        record.base_url,
        format!("http://{other_addr}"),
        "interrupted address change must keep the old address"
    );
    assert_eq!(
        all_states(&fixture.harness).await.len(),
        2,
        "interrupted delete and address change must keep both ledgers"
    );
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(other.state().regular_up, 0);
    assert_eq!(new_mock.state().regular_up, 0);
}

#[tokio::test]
async fn shutdown_without_throttle_sends_no_requests() {
    let fixture = setup().await;
    let started = Instant::now();
    fixture.service.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "idle shutdown must not wait for downloaders"
    );
    assert!(
        fixture.mock.state().requests.is_empty(),
        "idle shutdown must not contact downloaders: {:?}",
        fixture.mock.state().requests
    );
}

#[tokio::test]
async fn failed_preflight_entry_is_reported() {
    let fixture = setup().await;
    fixture.mock.state().fail_preferences = true;
    let entries = fixture.service.preflight(None).await.expect("preflight");
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].ok);
    assert_eq!(entries[0].error, Some("preflight_failed"));
}

#[tokio::test]
async fn delete_selected_downloader_does_not_throttle_other_downloader() {
    let fixture = setup().await;
    let other_mock = QbMock::new(0, 0);
    let (other_id, _) = add_qb_downloader(&fixture.harness, other_mock.clone(), "other").await;
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(true),
            total_upload_kib: Some(10_000),
            min_upload_floor_kib: Some(256),
            cooldown_secs: Some(5),
            downloader_ids: Some(vec![fixture.downloader_id]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("select only first downloader");
    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete selected")
    );
    wan_session(&fixture, 8_000_000);
    wait_check().await;
    fixture.service.tick().await.expect("tick after delete");
    assert_eq!(other_mock.state().regular_up, 0);
    let restarted = restart_service(&fixture);
    wait_check().await;
    restarted.tick().await.expect("restart tick");
    assert_eq!(other_mock.state().regular_up, 0);
    let status = restarted.status().await.expect("status");
    assert_eq!(
        status.config.downloader_ids,
        vec![fixture.downloader_id],
        "stale id is harmless and must be kept"
    );
    let _ = other_id;
}
#[tokio::test]
async fn offline_failure_clears_verification_and_sets_check_failed() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.mock.state().up_speed = 100_000;
    wait_check().await;
    fixture.service.tick().await.expect("verify");
    fixture.mock.state().fail_transfer_info = true;
    wait_check().await;
    fixture.service.tick().await.expect("failure recorded");
    let status = fixture.service.status().await.expect("status");
    assert_eq!(status.downloaders[0].upload.observed_bps, None);
    assert_eq!(status.downloaders[0].upload.verification_ok, None);
    assert_eq!(
        status.downloaders[0].upload.diagnostic.as_deref(),
        Some("check_failed")
    );
}

#[tokio::test]
async fn transmission_alt_mode_switch_during_playback_keeps_both_limits() {
    let (_harness, mock, _downloader_id, tracker, service) = setup_transmission(
        "transmission-alt",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 500,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 800,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 100,
            "alt-speed-down": 200,
            "utp-enabled": true,
            "alt-speed-enabled": false
        }),
    )
    .await;
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    service.tick().await.expect("apply");
    assert_eq!(mock.state().set_arguments.len(), 1);
    mock.state()
        .session
        .as_object_mut()
        .expect("session")
        .insert("alt-speed-enabled".to_owned(), json!(true));
    wait_check().await;
    service.tick().await.expect("alt switch");
    {
        let state = mock.state();
        assert_eq!(state.set_arguments.len(), 1, "alt switch must not write");
        assert_eq!(state.session["speed-limit-up"], json!(8739));
        assert_eq!(state.session["speed-limit-up-enabled"], json!(true));
        assert_eq!(state.session["alt-speed-up"], json!(100));
        assert_eq!(state.session["alt-speed-down"], json!(200));
    }
    tracker.clear();
    service.restore_all().await.expect("restore");
    {
        let state = mock.state();
        assert_eq!(state.session["speed-limit-up"], json!(500));
        assert_eq!(state.session["speed-limit-up-enabled"], json!(false));
        assert_eq!(state.session["alt-speed-up"], json!(100));
        assert_eq!(state.session["alt-speed-down"], json!(200));
        assert_eq!(state.session["alt-speed-enabled"], json!(true));
    }
}

#[tokio::test]
async fn status_before_tick_does_not_release_residual_limit() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    fixture.tracker.clear();
    let restarted = restart_service(&fixture);
    let status = restarted.status().await.expect("status loads config");
    assert!(status.config.enabled);
    assert!(repo_state(&fixture).await.is_some());
    restarted.tick().await.expect("tick releases residual");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn update_config_before_tick_still_releases_residual_limit() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.tracker.clear();
    let restarted = restart_service(&fixture);
    restarted
        .update_config(enabled_config(12_000, 256))
        .await
        .expect("update config releases");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn preflight_runs_concurrently() {
    let fixture =
        setup_with_interval("preflight-concurrent", Duration::from_millis(50), 0, 0).await;
    let slow_a = QbMock::new(0, 0);
    slow_a.gate.hold.store(true, Ordering::SeqCst);
    add_qb_downloader(&fixture.harness, slow_a.clone(), "preflight-slow-a").await;
    let slow_b = QbMock::new(0, 0);
    slow_b.gate.hold.store(true, Ordering::SeqCst);
    add_qb_downloader(&fixture.harness, slow_b.clone(), "preflight-slow-b").await;
    let service = fixture.service.clone();
    let task = tokio::spawn(async move { service.preflight(None).await });
    tokio::time::timeout(Duration::from_secs(2), slow_a.gate.started.notified())
        .await
        .expect("slow-a preflight starts");
    tokio::time::timeout(Duration::from_secs(2), slow_b.gate.started.notified())
        .await
        .expect("slow-b preflight starts while slow-a is held");
    slow_a.gate.release.notify_one();
    slow_b.gate.release.notify_one();
    let entries = task.await.expect("join").expect("preflight");
    assert_eq!(entries.len(), 3);
}

#[tokio::test]
async fn preflight_empty_list_selects_all_configured_downloaders() {
    let fixture = setup().await;
    let second_mock = QbMock::new(0, 0);
    let (second_id, _) =
        add_qb_downloader(&fixture.harness, second_mock, "preflight-unselected").await;
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(true),
            downloader_ids: Some(vec![fixture.downloader_id]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("configure selection");
    let configured = fixture
        .service
        .preflight(None)
        .await
        .expect("preflight all");
    assert_eq!(configured.len(), 1);
    assert_eq!(configured[0].downloader_id, fixture.downloader_id);
    let empty = fixture
        .service
        .preflight(Some(Vec::new()))
        .await
        .expect("preflight empty list");
    assert_eq!(
        empty
            .iter()
            .map(|entry| entry.downloader_id)
            .collect::<Vec<_>>(),
        configured
            .iter()
            .map(|entry| entry.downloader_id)
            .collect::<Vec<_>>(),
        "empty list must select the same configured downloaders as None"
    );
    assert!(empty[0].ok);
    let explicit = fixture
        .service
        .preflight(Some(vec![second_id]))
        .await
        .expect("preflight explicit");
    assert_eq!(explicit.len(), 1);
    assert_eq!(explicit[0].downloader_id, second_id);
}

#[tokio::test]
async fn duplicate_address_has_single_owner_and_restores_cleanly() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("first applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let base_url = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("get")
        .expect("exists")
        .base_url;

    // 先后加入：第二条同地址配置在播放开始后加入。
    let equivalent_url = format!("{}/", base_url.replacen("http://", "HTTP://", 1));
    let second_id = add_qb_downloader_at(&fixture.harness, &equivalent_url, "qb-duplicate").await;
    fixture.service.tick().await.expect("duplicate added");
    let states = all_states(&fixture.harness).await;
    assert_eq!(states.len(), 1, "one address must keep one ledger row");
    let owner = states[0].downloader_id;
    assert_eq!(owner, fixture.downloader_id);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);

    // 停用负责的那条：它先放手，下一轮另一条才接管。
    fixture
        .harness
        .downloaders
        .update(
            owner,
            &DownloaderPatch {
                is_active: Some(false),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("disable owner");
    fixture.service.tick().await.expect("owner releases");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    wait_check().await;
    fixture
        .service
        .tick()
        .await
        .expect("owner confirms release");
    assert!(all_states(&fixture.harness).await.is_empty());
    fixture.service.tick().await.expect("second takes over");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let states = all_states(&fixture.harness).await;
    assert_eq!(states.len(), 1, "one address must keep one ledger row");
    assert_eq!(states[0].downloader_id, second_id);

    // 全部结束后还原到原始值。
    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore after disable");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = all_states(&fixture.harness).await;
    assert_eq!(pending.len(), 1);
    assert!(pending[0].ledgers[0].is_occupied());
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());

    // 历史版本可能给同一地址留下两条账本行：每轮只处理优先的一条，最终都清掉。
    let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
    for downloader_id in [owner, second_id] {
        let mut state = PlaybackThrottleState::new(downloader_id);
        state.ledgers[0] = ThrottleLedger {
            baseline: Some(SpeedLimit {
                bytes: 0,
                enabled: false,
            }),
            written: vec![TARGET_UP],
        };
        repo.save_state(&state)
            .await
            .expect("seed historical ledger");
    }
    fixture.mock.state().regular_up = TARGET_UP;
    let restarted = restart_service(&fixture);
    restarted
        .restore_all()
        .await
        .expect("release first historical ledger");
    assert_eq!(all_states(&fixture.harness).await.len(), 2);
    assert_eq!(fixture.mock.state().regular_up, 0);
    wait_check().await;
    restarted
        .tick()
        .await
        .expect("confirm first historical ledger");
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    restarted
        .tick()
        .await
        .expect("drain second historical ledger");
    assert!(all_states(&fixture.harness).await.is_empty());
    assert_eq!(fixture.mock.state().regular_up, 0);

    // 重新启用第一条，两条同时处于可限速状态后删除负责的那条。
    fixture
        .harness
        .downloaders
        .update(
            owner,
            &DownloaderPatch {
                is_active: Some(true),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("re-enable first");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("first applies again");
    let states = all_states(&fixture.harness).await;
    assert_eq!(states.len(), 1);
    let current_owner = states[0].downloader_id;
    assert_eq!(current_owner, owner);
    assert!(
        fixture
            .service
            .delete_downloader(current_owner)
            .await
            .expect("delete owner")
    );
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert!(all_states(&fixture.harness).await.is_empty());
    fixture.service.tick().await.expect("remaining takes over");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let states = all_states(&fixture.harness).await;
    assert_eq!(states.len(), 1, "one address must keep one ledger row");
    assert_eq!(states[0].downloader_id, second_id);

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("final restore");
    assert_eq!(fixture.mock.state().regular_up, 0);
    let pending = all_states(&fixture.harness).await;
    assert_eq!(pending.len(), 1);
    assert!(pending[0].ledgers[0].is_occupied());
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_address_online_restores_old_and_limits_new() {
    let fixture = setup().await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);

    let updated = update_downloader_address(&fixture, format!("http://{new_addr}")).await;
    assert!(updated.is_some());
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "old address must be restored"
    );
    assert_eq!(
        new_mock.state().regular_up,
        TARGET_UP,
        "new address must be limited"
    );
    assert_eq!(all_states(&fixture.harness).await.len(), 1);

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore new");
    assert_eq!(new_mock.state().regular_up, 0);
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());

    // kind 变化同样触发按旧记录放手。
    wan_session(&fixture, 8_000_000);
    fixture
        .service
        .tick()
        .await
        .expect("apply before kind change");
    assert_eq!(new_mock.state().regular_up, TARGET_UP);
    let changed_kind = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                kind: Some(DownloaderKind::Transmission),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("kind update");
    assert_eq!(
        changed_kind.expect("updated").kind,
        DownloaderKind::Transmission
    );
    assert_eq!(
        new_mock.state().regular_up,
        0,
        "kind change must release the old record"
    );
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_address_after_restore_write_does_not_carry_old_ledger_to_new_machine() {
    let fixture = setup().await;
    let new_mock = QbMock::new(TARGET_UP, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);

    let updated = update_downloader_address(&fixture, format!("http://{new_addr}")).await;
    assert!(updated.is_some());
    assert_eq!(
        new_mock.state().regular_up,
        TARGET_UP,
        "new machine's current limit must stay its own baseline"
    );

    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore new machine");
    assert_eq!(
        new_mock.state().regular_up,
        TARGET_UP,
        "old machine's baseline must never be written to the new machine"
    );
    assert_eq!(new_mock.state().alt_up, 0);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_address_offline_same_machine_restores_true_baseline() {
    let fixture = setup().await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    let target = fixture.mock.state().regular_up;
    assert_eq!(target, TARGET_UP);
    // 同一台机器：新地址看到的是旧地址刚写进去的目标值。
    new_mock.state().regular_up = target;
    fixture.mock.state().fail_preferences = true;

    let updated = update_downloader_address(&fixture, format!("http://{new_addr}")).await;
    assert!(
        updated.is_some(),
        "offline old address must not block update"
    );
    assert_eq!(
        all_states(&fixture.harness).await.len(),
        1,
        "ledger must be kept"
    );
    assert_eq!(new_mock.state().regular_up, TARGET_UP);

    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore same machine");
    assert_eq!(
        new_mock.state().regular_up,
        0,
        "kept ledger must restore the true original value"
    );
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_address_offline_other_machine_keeps_its_own_limit() {
    let fixture = setup().await;
    let new_mock = QbMock::new(2_000_000, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    fixture.mock.state().fail_preferences = true;

    let updated = update_downloader_address(&fixture, format!("http://{new_addr}")).await;
    assert!(
        updated.is_some(),
        "offline old address must not block update"
    );
    assert_eq!(new_mock.state().regular_up, 2_000_000);
    assert_eq!(
        all_states(&fixture.harness).await.len(),
        1,
        "ledger must be kept"
    );

    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore other machine");
    assert_eq!(
        new_mock.state().regular_up,
        2_000_000,
        "other machine's own limit must not be changed"
    );
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    assert_eq!(new_mock.state().alt_up, 0);
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_address_offline_new_unlimited_machine_is_limited_as_new() {
    let fixture = setup_with_interval(
        "offline-new-unlimited-qb",
        Duration::from_millis(40),
        20_000 * 1024,
        0,
    )
    .await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    fixture.mock.state().fail_preferences = true;

    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                base_url: Some(format!("http://{new_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.id, fixture.downloader_id);
    fixture.service.tick().await.expect("reconcile new machine");
    assert_eq!(
        new_mock.state().regular_up,
        TARGET_UP,
        "an unlimited new machine is another machine, not the user switching the limit off"
    );

    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("restore new machine");
    assert_eq!(
        new_mock.state().regular_up,
        0,
        "restore must use the new machine's own baseline"
    );
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_address_offline_new_unlimited_transmission_machine_is_limited_as_new() {
    let (_harness, old_mock, downloader_id, tracker, service) = setup_transmission(
        "offline-new-unlimited-tr",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 20_000,
            "speed-limit-up-enabled": true,
            "speed-limit-down": 0,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 0,
            "alt-speed-enabled": false
        }),
    )
    .await;
    let new_mock = TrMock::new(json!({
        "version": "4.0.6",
        "speed-limit-up": 0,
        "speed-limit-up-enabled": false,
        "speed-limit-down": 0,
        "speed-limit-down-enabled": false,
        "alt-speed-up": 0,
        "alt-speed-down": 0,
        "alt-speed-enabled": false
    }));
    let new_addr = spawn_transmission_mock(new_mock.clone()).await;
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    service.tick().await.expect("old applies");
    assert_eq!(
        old_mock.state().session["speed-limit-up-enabled"],
        json!(true)
    );
    old_mock.state().fail_set = true;

    let updated = service
        .update_downloader(
            downloader_id,
            &DownloaderPatch {
                base_url: Some(format!("http://{new_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.id, downloader_id);
    service.tick().await.expect("reconcile new machine");
    assert_eq!(
        new_mock.state().session["speed-limit-up-enabled"],
        json!(true),
        "unlimited Transmission must be limited as a new machine"
    );

    tracker.clear();
    service.restore_all().await.expect("restore new machine");
    assert_eq!(
        new_mock.state().session["speed-limit-up-enabled"],
        json!(false),
        "restore must use the new machine's own baseline"
    );
    assert_eq!(new_mock.state().session["speed-limit-up"], json!(0));
}

#[tokio::test]
async fn update_address_offline_disabled_transmission_preset_matching_written_is_new() {
    let (_harness, old_mock, downloader_id, tracker, service) = setup_transmission(
        "offline-disabled-preset-tr",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 20_000,
            "speed-limit-up-enabled": true,
            "speed-limit-down": 0,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 0,
            "alt-speed-enabled": false
        }),
    )
    .await;
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    service.tick().await.expect("old applies");
    let written = old_mock.state().session["speed-limit-up"].clone();
    assert_eq!(
        old_mock.state().session["speed-limit-up-enabled"],
        json!(true)
    );
    old_mock.state().fail_set = true;
    let new_mock = TrMock::new(json!({
        "version": "4.0.6",
        "speed-limit-up": written,
        "speed-limit-up-enabled": false,
        "speed-limit-down": 0,
        "speed-limit-down-enabled": false,
        "alt-speed-up": 0,
        "alt-speed-down": 0,
        "alt-speed-enabled": false
    }));
    let new_addr = spawn_transmission_mock(new_mock.clone()).await;
    service
        .update_downloader(
            downloader_id,
            &DownloaderPatch {
                base_url: Some(format!("http://{new_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    service.tick().await.expect("reconcile new machine");
    assert_eq!(
        new_mock.state().session["speed-limit-up-enabled"],
        json!(true),
        "a disabled preset equal to our written value is not our write"
    );
}

#[tokio::test]
async fn update_address_offline_survives_restart_before_first_reconcile() {
    let fixture = setup_with_interval(
        "offline-new-unlimited-restart",
        Duration::from_millis(40),
        20_000 * 1024,
        0,
    )
    .await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    fixture.mock.state().fail_preferences = true;

    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                base_url: Some(format!("http://{new_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.id, fixture.downloader_id);
    let restarted = restart_service(&fixture);
    restarted
        .tick()
        .await
        .expect("restart reconciles new machine");
    assert_eq!(
        new_mock.state().regular_up,
        TARGET_UP,
        "persisted ledger must still recognise the new machine after restart"
    );
}

#[tokio::test]
async fn failed_update_keeps_ledger_for_old_endpoint() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);

    let old_base_url = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("get")
        .expect("exists")
        .base_url;
    let (other_id, other_addr) =
        add_qb_downloader(&fixture.harness, QbMock::new(0, 0), "qb-other").await;
    fixture.mock.state().fail_preferences = true;
    let error = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                name: Some("qb-other".to_owned()),
                base_url: Some(format!("http://{other_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect_err("duplicate name must fail update");
    assert!(
        matches!(
            error,
            omni_engine::PlaybackThrottleError::Storage(
                omni_storage::StorageError::DownloaderNameConflict(_)
            )
        ),
        "{error:?}"
    );
    let record = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(record.base_url, old_base_url);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let states = all_states(&fixture.harness).await;
    assert_eq!(states.len(), 1, "failed update must keep the old ledger");
    assert_eq!(states[0].downloader_id, fixture.downloader_id);
    assert!(states.iter().all(|state| state.downloader_id != other_id));
}

#[tokio::test]
async fn kind_change_after_failed_release_drops_old_ledger() {
    let fixture = setup().await;
    let tr_mock = TrMock::new(json!({
        "version": "4.0.6",
        "speed-limit-up": 0,
        "speed-limit-up-enabled": false,
        "speed-limit-down": 0,
        "speed-limit-down-enabled": false,
        "alt-speed-up": 1024,
        "alt-speed-down": 0,
        "alt-speed-enabled": false
    }));
    let tr_addr = spawn_transmission_mock(tr_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(1_000, 1_000))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(fixture.mock.state().regular_up, 1_024_000);

    fixture.mock.state().fail_preferences = true;
    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                kind: Some(DownloaderKind::Transmission),
                base_url: Some(format!("http://{tr_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("kind update")
        .expect("exists");
    assert_eq!(updated.kind, DownloaderKind::Transmission);
    assert!(
        all_states(&fixture.harness).await.is_empty(),
        "kind change must drop the old ledger after successful update"
    );

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    let session = tr_mock.state().session.clone();
    assert_eq!(
        session["alt-speed-up"],
        json!(1024),
        "restore must not write qBittorrent's 0 into Transmission alt limit"
    );
}

#[tokio::test]
async fn ledger_delete_failure_rolls_back_downloader_update() {
    let fixture = setup().await;
    let tr_mock = TrMock::new(json!({
        "version": "4.0.6",
        "speed-limit-up": 0,
        "speed-limit-up-enabled": false,
        "speed-limit-down": 0,
        "speed-limit-down-enabled": false,
        "alt-speed-up": 1024,
        "alt-speed-down": 0,
        "alt-speed-enabled": false
    }));
    let tr_addr = spawn_transmission_mock(tr_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(1_000, 1_000))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    let before = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("get")
        .expect("exists");

    fixture.mock.state().fail_preferences = true;
    sqlx::query(
        "CREATE TRIGGER fail_ledger_delete BEFORE DELETE ON playback_throttle_state \
         BEGIN SELECT RAISE(ABORT, 'ledger delete failed'); END",
    )
    .execute(fixture.harness.db.pool())
    .await
    .expect("trigger");
    let patch = DownloaderPatch {
        kind: Some(DownloaderKind::Transmission),
        base_url: Some(format!("http://{tr_addr}")),
        ..DownloaderPatch::default()
    };
    let error = fixture
        .service
        .update_downloader(fixture.downloader_id, &patch)
        .await
        .expect_err("ledger delete failure");
    assert!(
        matches!(
            error,
            omni_engine::PlaybackThrottleError::Storage(omni_storage::StorageError::Database(_))
        ),
        "{error:?}"
    );
    let after = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(
        after, before,
        "failed ledger delete must roll back the update"
    );
    assert_eq!(
        all_states(&fixture.harness).await.len(),
        1,
        "failed ledger delete must keep the old ledger"
    );

    sqlx::query("DROP TRIGGER fail_ledger_delete")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop trigger");
    let updated = fixture
        .service
        .update_downloader(fixture.downloader_id, &patch)
        .await
        .expect("kind update")
        .expect("exists");
    assert_eq!(updated.kind, DownloaderKind::Transmission);
    assert!(
        all_states(&fixture.harness).await.is_empty(),
        "kind change must drop the old ledger after successful update"
    );
}

#[tokio::test]
async fn update_address_only_clears_ledger_when_another_record_has_one() {
    #[derive(Clone, Copy)]
    enum Other {
        Disabled,
        Unselected,
        SelectedNoLedger,
        WithLedger,
    }
    for other in [
        Other::Disabled,
        Other::Unselected,
        Other::SelectedNoLedger,
        Other::WithLedger,
    ] {
        let name = match other {
            Other::Disabled => "disabled",
            Other::Unselected => "unselected",
            Other::SelectedNoLedger => "selected-no-ledger",
            Other::WithLedger => "with-ledger",
        };
        for same_machine in [false, true] {
            let fixture = setup_with_interval(
                &format!("address-owner-{name}-{same_machine}"),
                Duration::from_millis(40),
                0,
                0,
            )
            .await;
            let has_ledger = matches!(other, Other::WithLedger);
            let limited = has_ledger || same_machine;
            let new_mock = QbMock::new(
                if limited { TARGET_UP } else { 0 },
                if limited { TARGET_UP } else { 0 },
            );
            let (other_id, other_addr) =
                add_qb_downloader(&fixture.harness, new_mock.clone(), "other").await;
            if matches!(other, Other::Disabled) {
                fixture
                    .harness
                    .downloaders
                    .update(
                        other_id,
                        &DownloaderPatch {
                            is_active: Some(false),
                            ..DownloaderPatch::default()
                        },
                        false,
                    )
                    .await
                    .expect("disable other");
            }
            let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
            let ledger = ThrottleLedger {
                baseline: Some(SpeedLimit {
                    bytes: 0,
                    enabled: false,
                }),
                written: vec![TARGET_UP],
            };
            let mut a_state = PlaybackThrottleState::new(fixture.downloader_id);
            a_state.ledgers[0] = ledger.clone();
            a_state.ledgers[2] = ledger.clone();
            repo.save_state(&a_state).await.expect("save A ledger");
            if has_ledger {
                let mut b_state = PlaybackThrottleState::new(other_id);
                b_state.ledgers[0] = ledger.clone();
                b_state.ledgers[2] = ledger;
                repo.save_state(&b_state).await.expect("save B ledger");
            }
            let mut config = enabled_config(10_000, 256);
            if matches!(other, Other::Unselected) {
                config.downloader_ids = Some(vec![fixture.downloader_id]);
            }
            repo.update_config(&config).await.expect("enable config");
            fixture.mock.state().regular_up = TARGET_UP;
            fixture.mock.state().alt_up = TARGET_UP;
            fixture.mock.state().fail_preferences = true;
            fixture
                .service
                .update_downloader(
                    fixture.downloader_id,
                    &DownloaderPatch {
                        base_url: Some(format!("http://{other_addr}")),
                        ..DownloaderPatch::default()
                    },
                )
                .await
                .expect("update address");
            let states = all_states(&fixture.harness).await;
            let a_still = states
                .iter()
                .any(|state| state.downloader_id == fixture.downloader_id);
            if has_ledger {
                assert!(!a_still, "{name}/{same_machine}: B owns the machine");
                assert_eq!(states.len(), 1);
                assert_eq!(states[0].downloader_id, other_id);
            } else {
                assert!(a_still, "{name}/{same_machine}: A must keep its ledger");
            }
            fixture.service.restore_all().await.expect("restore");
            assert_eq!(
                new_mock.state().regular_up,
                0,
                "{name}/{same_machine}: regular baseline"
            );
            assert_eq!(
                new_mock.state().alt_up,
                0,
                "{name}/{same_machine}: alt baseline"
            );
            confirm_restore(&fixture).await;
            assert!(
                all_states(&fixture.harness).await.is_empty(),
                "{name}/{same_machine}: ledger clears after readback"
            );
        }
    }
}

#[tokio::test]
async fn failed_release_leaves_the_ledger_to_another_record_of_the_machine() {
    for (name, moved, other_active, own_baseline) in [
        ("delete", false, true, None),
        ("move", true, false, None),
        ("delete-own-ledger", false, true, Some(9_999_360)),
        ("move-own-ledger", true, true, Some(9_999_360)),
    ] {
        let fixture =
            setup_with_interval(&format!("handover-{name}"), Duration::from_millis(40), 0, 0).await;
        let downloaders = &fixture.harness.downloaders;
        let other_id =
            add_qb_downloader_at(&fixture.harness, &fixture.record.base_url, "other").await;
        let activity = DownloaderPatch {
            is_active: Some(other_active),
            ..DownloaderPatch::default()
        };
        downloaders
            .update(other_id, &activity, false)
            .await
            .expect("other record");
        let repo = PlaybackThrottleRepo::new(fixture.harness.db.pool().clone());
        for (id, baseline) in [(fixture.downloader_id, Some(0)), (other_id, own_baseline)] {
            let Some(bytes) = baseline else { continue };
            let mut state = PlaybackThrottleState::new(id);
            state.ledgers[0] = ThrottleLedger {
                baseline: Some(SpeedLimit {
                    bytes,
                    enabled: bytes > 0,
                }),
                written: vec![TARGET_UP],
            };
            repo.save_state(&state).await.expect("seed ledger");
        }
        repo.update_config(&enabled_config(10_000, 256))
            .await
            .expect("enable config");
        fixture.mock.state().regular_up = TARGET_UP;
        let wrong_password = DownloaderPatch {
            password: Some(Some("wrong".to_owned())),
            ..DownloaderPatch::default()
        };
        downloaders
            .update(fixture.downloader_id, &wrong_password, false)
            .await
            .expect("stale password");

        wan_session(&fixture, 8_000_000);
        if moved {
            update_downloader_address(&fixture, "http://127.0.0.1:9".to_owned()).await;
        } else {
            fixture
                .service
                .delete_downloader(fixture.downloader_id)
                .await
                .expect("delete");
        }
        fixture.service.tick().await.expect("other takes over");
        fixture.tracker.clear();
        let _ = fixture.service.restore_all().await;
        assert_eq!(
            fixture.mock.state().regular_up,
            own_baseline.unwrap_or(0),
            "{name}: the remaining record restores the user's limit"
        );
        confirm_restore(&fixture).await;
        assert!(
            all_states(&fixture.harness)
                .await
                .iter()
                .all(|state| state.downloader_id != other_id),
            "{name}: ledger clears after readback"
        );
    }
}

#[tokio::test]
async fn update_address_colliding_with_another_downloader_keeps_its_baseline() {
    for (old_baseline, other_baseline) in [(9_999_360u64, 0u64), (0, 9_999_360)] {
        let fixture = setup_with_interval(
            &format!("address-collision-{old_baseline}-{other_baseline}"),
            Duration::from_millis(40),
            0,
            0,
        )
        .await;
        fixture.mock.state().regular_up = old_baseline;
        let other_mock = QbMock::new(other_baseline, 0);
        let (other_id, other_addr) =
            add_qb_downloader(&fixture.harness, other_mock.clone(), "qb-other").await;
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("apply both");
        let target = fixture.mock.state().regular_up;
        assert_eq!(target, 4_369_408);
        assert_eq!(other_mock.state().regular_up, target);
        let states = all_states(&fixture.harness).await;
        assert_eq!(states.len(), 2);
        let expected_other_baseline = SpeedLimit {
            bytes: other_baseline,
            enabled: other_baseline > 0,
        };
        let other_state = states
            .iter()
            .find(|state| state.downloader_id == other_id)
            .expect("other ledger");
        assert_eq!(
            other_state.ledgers[0].baseline,
            Some(expected_other_baseline)
        );

        fixture.mock.state().fail_preferences = true;
        let updated = update_downloader_address(&fixture, format!("http://{other_addr}")).await;
        assert!(updated.is_some());
        let states = all_states(&fixture.harness).await;
        assert_eq!(states.len(), 1, "colliding old ledger must be removed");
        assert_eq!(
            states[0].downloader_id, other_id,
            "the machine at the new endpoint must keep its own ledger"
        );
        assert_eq!(
            states[0].ledgers[0].baseline,
            Some(expected_other_baseline),
            "the new endpoint's baseline must be preserved"
        );

        fixture.tracker.clear();
        fixture.service.restore_all().await.expect("restore");
        assert_eq!(
            other_mock.state().regular_up,
            other_baseline,
            "the machine at the new endpoint must return to its own baseline"
        );
        assert_eq!(all_states(&fixture.harness).await.len(), 1);
        confirm_restore(&fixture).await;
        assert!(all_states(&fixture.harness).await.is_empty());
    }
}

#[tokio::test]
async fn update_name_or_category_does_not_release_or_clear_ledger() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);

    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                name: Some("renamed-downloader".to_owned()),
                default_category: Some(Some("books".to_owned())),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update metadata");
    assert!(updated.is_some());
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);

    // 等价写法（大小写、末尾斜杠）不算地址变化，不得触发放手。
    let base_url = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("get")
        .expect("exists")
        .base_url;
    let equivalent_url = format!("{}/", base_url.replacen("http://", "HTTP://", 1));
    let equivalent = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                base_url: Some(equivalent_url),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("equivalent update");
    assert!(equivalent.is_some());
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);

    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
    confirm_restore(&fixture).await;
    assert!(all_states(&fixture.harness).await.is_empty());
}

#[tokio::test]
async fn update_credentials_evicts_old_control_state() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    let controls = fixture.harness.http.downloader_controls();
    controls.state(&fixture.record).mark_credentials_rejected();
    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                username: Some(Some("other-user".to_owned())),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("downloader exists");
    assert!(
        !controls.state(&fixture.record).credentials_rejected(),
        "old identity state must be evicted on update"
    );
    assert!(!controls.state(&updated).credentials_rejected());
}

#[tokio::test]
async fn update_address_clears_open_circuit_for_next_reconcile() {
    let fixture = setup().await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.state().fail_preferences = true;
    trip_circuit(&fixture);

    let updated = update_downloader_address(&fixture, format!("http://{new_addr}")).await;
    assert!(updated.is_some());
    fixture
        .service
        .tick()
        .await
        .expect("next reconcile must succeed");
    assert_eq!(
        new_mock.state().regular_up,
        TARGET_UP,
        "new address must not be blocked by old address circuit"
    );
}

#[tokio::test]
async fn update_address_evicts_old_session_before_next_reconcile() {
    let fixture = setup().await;
    let new_mock = QbMock::new(0, 0);
    new_mock.state().cookie = "new-session".to_owned();
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("old applies");
    assert_eq!(
        fixture
            .mock
            .state()
            .cookies
            .last()
            .cloned()
            .flatten()
            .as_deref(),
        Some("SID=throttle-sid")
    );

    let updated = update_downloader_address(&fixture, format!("http://{new_addr}")).await;
    assert!(updated.is_some());
    fixture.service.tick().await.expect("next reconcile");
    let cookies = new_mock.state().cookies.clone();
    assert!(!cookies.is_empty(), "new address must be contacted");
    assert!(
        cookies
            .iter()
            .all(|cookie| cookie.as_deref() != Some("SID=throttle-sid")),
        "old session cookie must not be sent to new address: {cookies:?}"
    );
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.as_deref() == Some("SID=new-session")),
        "new address must establish its own session: {cookies:?}"
    );
}

#[tokio::test]
async fn rename_does_not_wait_for_throttle_operation_lock() {
    let fixture = setup_with_interval("rename-no-lock", Duration::from_millis(40), 0, 0).await;
    let service = Arc::new(
        PlaybackThrottleService::new(
            PlaybackThrottleRepo::new(fixture.harness.db.pool().clone()),
            fixture.harness.downloaders.clone(),
            fixture.harness.http.clone(),
            fixture.tracker.clone(),
        )
        .with_check_interval(Duration::from_millis(40)),
    );
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.gate.hold.store(true, Ordering::SeqCst);
    let tick_service = Arc::clone(&service);
    let tick = tokio::spawn(async move { tick_service.tick().await });
    fixture.mock.gate.started.notified().await;
    let updated = tokio::time::timeout(
        Duration::from_secs(2),
        service.update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                name: Some("renamed-while-busy".to_owned()),
                ..DownloaderPatch::default()
            },
        ),
    )
    .await
    .expect("name-only update waited for throttle lock")
    .expect("rename");
    assert!(updated.is_some());
    fixture.mock.gate.release.notify_one();
    tick.await.expect("join").expect("tick");
}

#[tokio::test]
async fn password_update_clears_stale_failure_backoff() {
    let fixture = setup().await;
    fail_into_backoff(&fixture).await;
    fixture.mock.state().password = "new-password".to_owned();
    assert_update_clears_backoff(
        &fixture,
        DownloaderPatch {
            password: Some(Some("new-password".to_owned())),
            ..DownloaderPatch::default()
        },
    )
    .await;
}

#[tokio::test]
async fn timeout_update_clears_stale_failure_backoff() {
    let fixture = setup().await;
    fail_into_backoff(&fixture).await;
    assert_update_clears_backoff(
        &fixture,
        DownloaderPatch {
            timeout_secs: Some(10),
            ..DownloaderPatch::default()
        },
    )
    .await;
}

#[tokio::test]
async fn reenable_clears_stale_failure_backoff() {
    let fixture = setup().await;
    fail_into_backoff(&fixture).await;
    fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                is_active: Some(false),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("disable")
        .expect("downloader exists");
    assert_update_clears_backoff(
        &fixture,
        DownloaderPatch {
            is_active: Some(true),
            ..DownloaderPatch::default()
        },
    )
    .await;
}

#[tokio::test]
async fn rename_reconciles_once_without_writing() {
    let fixture = setup_with_interval("rename-read-only", Duration::from_secs(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let reads_before = transfer_info_reads(&fixture);
    let writes_before = fixture.mock.state().set_preferences.len();
    fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                name: Some("renamed".to_owned()),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("rename")
        .expect("downloader exists");
    fixture.service.tick().await.expect("tick after rename");
    assert_eq!(
        transfer_info_reads(&fixture),
        reads_before + 1,
        "rename must trigger at most one extra reconcile read"
    );
    assert_eq!(
        fixture.mock.state().set_preferences.len(),
        writes_before,
        "rename must not write limits"
    );
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(all_states(&fixture.harness).await.len(), 1);
}

#[tokio::test]
async fn bandwidth_is_split_across_target_downloaders_and_recalculated() {
    let fixture = setup().await;
    let second_mock = QbMock::new(0, 0);
    let (second_id, _) = add_qb_downloader(&fixture.harness, second_mock.clone(), "second").await;
    fixture
        .service
        .update_config(both_config())
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    lan_session(&fixture);
    fixture.service.tick().await.expect("split apply");
    assert_eq!(
        fixture.mock.state().regular_up,
        4_369_408,
        "two targeted downloaders share the upload total"
    );
    assert_eq!(fixture.mock.state().regular_dl, 256_000);
    assert_eq!(second_mock.state().regular_up, 4_369_408);
    assert_eq!(second_mock.state().regular_dl, 256_000);

    assert!(
        fixture
            .service
            .delete_downloader(second_id)
            .await
            .expect("delete second")
    );
    fixture
        .service
        .tick()
        .await
        .expect("recalculate after delete");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().regular_dl, 512_000);

    let third_mock = QbMock::new(0, 0);
    add_qb_downloader(&fixture.harness, third_mock.clone(), "third").await;
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(true),
            total_upload_kib: Some(1),
            min_upload_floor_kib: Some(1),
            lan_download_limit_kib: Some(1),
            cooldown_secs: Some(5),
            downloader_ids: Some(Vec::new()),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("tiny totals");
    fixture.service.tick().await.expect("minimum apply");
    assert_eq!(fixture.mock.state().regular_up, 1024);
    assert_eq!(third_mock.state().regular_up, 1024);
    assert_eq!(fixture.mock.state().regular_dl, 1024);
    assert_eq!(third_mock.state().regular_dl, 1024);
}

#[tokio::test]
async fn target_change_stale_readback_rewrites_then_release_restores_baseline() {
    let fixture = setup().await;
    let t1 = TARGET_UP;
    let t2 = TARGET_UP + 2_048_000;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply T1");
    assert_eq!(fixture.mock.state().regular_up, t1);
    fixture
        .service
        .update_config(enabled_config(12_000, 256))
        .await
        .expect("change target to T2");
    assert_eq!(fixture.mock.state().regular_up, t2);
    assert_eq!(fixture.mock.state().alt_up, t2);
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].written, vec![t1, t2]);
    // 下载器重启后读回上一次落盘的 T1。
    {
        let mut state = fixture.mock.state();
        state.regular_up = t1;
        state.alt_up = t1;
    }
    wait_check().await;
    fixture.service.tick().await.expect("rewrite T2");
    assert_eq!(fixture.mock.state().regular_up, t2);
    assert_eq!(fixture.mock.state().alt_up, t2);
    // 稳定状态连续两轮不得改账本。
    sqlx::query(
        "CREATE TRIGGER throttle_state_stable BEFORE UPDATE ON playback_throttle_state \
         BEGIN SELECT RAISE(ABORT, 'stable state must not update ledger'); END",
    )
    .execute(fixture.harness.db.pool())
    .await
    .expect("trigger");
    wait_check().await;
    fixture.service.tick().await.expect("stable tick one");
    wait_check().await;
    fixture.service.tick().await.expect("stable tick two");
    sqlx::query("DROP TRIGGER throttle_state_stable")
        .execute(fixture.harness.db.pool())
        .await
        .expect("drop trigger");
    fixture.tracker.clear();
    fixture.service.restore_all().await.expect("restore");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(fixture.mock.state().alt_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore(&fixture).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn failed_release_after_stale_readback_retries_after_restart() {
    let fixture = setup().await;
    let t1 = TARGET_UP;
    let t2 = TARGET_UP + 2_048_000;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply T1");
    fixture
        .service
        .update_config(enabled_config(12_000, 256))
        .await
        .expect("change target to T2");
    assert_eq!(fixture.mock.state().regular_up, t2);
    {
        let mut state = fixture.mock.state();
        state.regular_up = t1;
        state.alt_up = t1;
        state.fail_set_preferences = true;
    }
    fixture.tracker.clear();
    fixture
        .service
        .restore_all()
        .await
        .expect("release attempt");
    assert_eq!(fixture.mock.state().regular_up, t1);
    let stored = repo_state(&fixture).await.expect("state row");
    assert_eq!(stored.ledgers[0].written, vec![t1, t2]);
    fixture.mock.state().fail_set_preferences = false;
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("recovery");
    assert_eq!(fixture.mock.state().regular_up, 0);
    assert_eq!(fixture.mock.state().alt_up, 0);
    let pending = repo_state(&fixture).await.expect("restore pending");
    assert!(pending.ledgers[0].is_occupied());
    confirm_restore_service(&restarted).await;
    assert!(repo_state(&fixture).await.is_none());
}

#[tokio::test]
async fn background_check_failures_do_not_open_user_circuit() {
    let fixture = setup_with_interval("background-breaker", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    fixture.mock.state().fail_transfer_info = true;
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(70)).await;
        fixture
            .service
            .tick()
            .await
            .expect("failing background tick");
    }
    assert_eq!(
        fixture
            .harness
            .http
            .downloader_controls()
            .state(&fixture.record)
            .breaker
            .state(),
        CircuitState::Closed,
        "background checks must not trip the user circuit breaker"
    );
    fixture.mock.state().fail_transfer_info = false;
    let entries = fixture
        .service
        .preflight(Some(vec![fixture.downloader_id]))
        .await
        .expect("preflight");
    assert!(entries[0].ok, "user operation must still reach downloader");
}

#[tokio::test]
async fn verification_and_preflight_use_active_alt_limit() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    {
        let mut state = fixture.mock.state();
        state.alt_speed = true;
        state.alt_up = 1_000_000;
        state.up_speed = 5_000_000;
    }
    tokio::time::sleep(Duration::from_millis(220)).await;
    fixture.service.tick().await.expect("verify alt");
    let status = fixture.service.status().await.expect("status");
    assert_eq!(
        status.downloaders[0].upload.verification_ok,
        Some(false),
        "speed above active alt limit must fail verification"
    );
    let entries = fixture
        .service
        .preflight(Some(vec![fixture.downloader_id]))
        .await
        .expect("preflight");
    assert_eq!(entries[0].upload_limit_bytes, 1_000_000);
    assert!(entries[0].upload_limit_enabled);
}

#[tokio::test]
async fn alt_mode_status_keeps_alt_baseline_across_ticks() {
    let fixture = setup().await;
    {
        let mut state = fixture.mock.state();
        state.regular_up = 0;
        state.alt_up = 10_000_000;
        state.alt_speed = true;
    }
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    let first = fixture.service.status().await.expect("status");
    assert_eq!(
        first.downloaders[0].upload.baseline_limit_bytes,
        Some(10_000_000)
    );
    assert_eq!(
        first.downloaders[0].upload.baseline_limit_enabled,
        Some(true)
    );
    wait_check().await;
    fixture.service.tick().await.expect("second tick");
    let second = fixture.service.status().await.expect("status");
    assert_eq!(
        second.downloaders[0].upload.baseline_limit_bytes,
        Some(10_000_000),
        "alt baseline must not jump to regular after both channels equal target"
    );
    assert_eq!(
        second.downloaders[0].upload.baseline_limit_enabled,
        Some(true)
    );
}

#[tokio::test]
async fn failed_update_reapplies_limit_on_next_tick() {
    let fixture = setup_with_interval("failed-update", Duration::from_secs(30), 0, 0).await;
    let (_other_id, _other_addr) =
        add_qb_downloader(&fixture.harness, QbMock::new(0, 0), "taken").await;
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    let mut config = enabled_config(10_000, 256);
    config.downloader_ids = Some(vec![fixture.downloader_id]);
    fixture.service.update_config(config).await.expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);

    let error = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                name: Some("taken".to_owned()),
                base_url: Some(format!("http://{new_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect_err("duplicate name must fail");
    assert!(
        matches!(error, omni_engine::PlaybackThrottleError::Storage(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "release must have written the old baseline before the database rejected the update"
    );
    fixture
        .service
        .tick()
        .await
        .expect("next tick must reapply immediately");
    assert_eq!(
        fixture.mock.state().regular_up,
        TARGET_UP,
        "failed update must not leave the throttle released until the stale check time"
    );
}

#[tokio::test]
async fn failed_delete_reapplies_limit_on_next_tick() {
    let fixture = setup_with_interval("failed-delete", Duration::from_secs(30), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    sqlx::query(
        "CREATE TRIGGER fail_downloader_delete BEFORE DELETE ON downloaders \
         BEGIN SELECT RAISE(ABORT, 'delete rejected'); END",
    )
    .execute(fixture.harness.db.pool())
    .await
    .expect("install failing delete trigger");

    let result = fixture
        .service
        .delete_downloader(fixture.downloader_id)
        .await;
    assert!(result.is_err(), "database delete must fail: {result:?}");
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "release must have written the old baseline before the database rejected the delete"
    );
    fixture
        .service
        .tick()
        .await
        .expect("next tick must reapply immediately");
    assert_eq!(
        fixture.mock.state().regular_up,
        TARGET_UP,
        "failed delete must not leave the throttle released until the stale check time"
    );
}

#[tokio::test]
async fn wrong_password_background_stops_after_first_rejection() {
    let fixture = setup_with_interval("wrong-password", Duration::from_millis(5), 0, 0).await;
    fixture.mock.state().password = "wrong-password".to_owned();
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture
        .service
        .tick()
        .await
        .expect("first tick fails login");
    assert_eq!(fixture.mock.state().login_requests, 1);
    assert_eq!(fixture.mock.state().failed_logins, 1);
    assert!(fixture.mock.state().banned_until.is_none());
    let status = fixture.service.status().await.expect("status");
    let entry = status
        .downloaders
        .iter()
        .find(|entry| entry.downloader_id == fixture.downloader_id)
        .expect("downloader status");
    assert_eq!(
        entry.upload.diagnostic.as_deref(),
        Some("login_rejected"),
        "status must expose the rejected login"
    );

    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        fixture.service.tick().await.expect("tick");
    }
    assert_eq!(
        fixture.mock.state().login_requests,
        1,
        "background must not retry rejected credentials"
    );
    assert_eq!(fixture.mock.state().failed_logins, 1);
    assert!(fixture.mock.state().banned_until.is_none());

    fixture.tracker.clear();
    fixture.service.tick().await.expect("stop");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("start again");
    assert_eq!(
        fixture.mock.state().login_requests,
        1,
        "target changes must not bypass the rejected credentials marker"
    );

    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    tokio::time::sleep(Duration::from_millis(30)).await;
    fixture.service.tick().await.expect("tick");
    assert_eq!(
        fixture.mock.state().login_requests,
        1,
        "fixing qBittorrent alone must not make background retry"
    );

    let result = fixture
        .harness
        .downloads
        .test_downloader(fixture.downloader_id)
        .await
        .expect("test connection");
    assert!(
        result.ok,
        "test connection must recover: {}",
        result.message
    );
    assert_eq!(fixture.mock.state().login_requests, 2);

    tokio::time::sleep(Duration::from_millis(150)).await;
    fixture.service.tick().await.expect("background resumes");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().login_requests, 2);
}

#[tokio::test]
async fn wrong_password_update_recovers_next_tick() {
    let fixture =
        setup_with_interval("wrong-password-update", Duration::from_millis(5), 0, 0).await;
    fixture.mock.state().password = "wrong-password".to_owned();
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture
        .service
        .tick()
        .await
        .expect("first tick fails login");
    assert_eq!(fixture.mock.state().login_requests, 1);

    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                password: Some(Some("wrong-password".to_owned())),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("downloader exists");
    assert_eq!(updated.id, fixture.downloader_id);
    tokio::time::sleep(Duration::from_millis(30)).await;
    fixture.service.tick().await.expect("tick");
    assert_eq!(fixture.mock.state().login_requests, 2);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[tokio::test]
async fn manual_restore_recovers_from_rejected_login() {
    let fixture =
        setup_with_interval("rejected-manual-restore", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().login_requests, 1);

    {
        let mut state = fixture.mock.state();
        state.password = "changed-in-qb".to_owned();
        state.cookie = "rotated-session".to_owned();
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    fixture.service.tick().await.expect("rejected relogin");
    assert_eq!(fixture.mock.state().login_requests, 2);
    let status = fixture.service.status().await.expect("status");
    assert_eq!(
        status.downloaders[0].upload.diagnostic.as_deref(),
        Some("login_rejected")
    );

    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    tokio::time::sleep(Duration::from_millis(40)).await;
    fixture.service.tick().await.expect("background skips");
    assert_eq!(fixture.mock.state().login_requests, 2);

    fixture
        .service
        .restore_all()
        .await
        .expect("manual restore must bypass rejected marker");
    assert_eq!(fixture.mock.state().login_requests, 3);
    assert_eq!(fixture.mock.state().regular_up, 0);
}

async fn reject_background_login(fixture: &Fixture) {
    {
        let mut state = fixture.mock.state();
        state.password = "wrong-password".to_owned();
        state.cookie = "rotated-session".to_owned();
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    fixture.service.tick().await.expect("rejected relogin");
    assert_eq!(fixture.mock.state().login_requests, 2);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[tokio::test]
async fn user_disable_releases_after_rejected_background_login() {
    let fixture = setup_with_interval("rejected-disable", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            enabled: Some(false),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("disable");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "disabling must attempt one login"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "disabling must release the limit"
    );
}

#[tokio::test]
async fn user_deselect_releases_after_rejected_background_login() {
    let fixture = setup_with_interval("rejected-deselect", Duration::from_millis(5), 0, 0).await;
    let (other_id, _) = add_qb_downloader(&fixture.harness, QbMock::new(0, 0), "other").await;
    let mut config = enabled_config(10_000, 256);
    config.downloader_ids = Some(vec![fixture.downloader_id]);
    fixture.service.update_config(config).await.expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    fixture
        .service
        .update_config(PlaybackThrottleConfigPatch {
            downloader_ids: Some(vec![other_id]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("deselect");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "deselecting must attempt one login"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "deselecting must release the limit"
    );
}

#[tokio::test]
async fn user_delete_releases_after_rejected_background_login() {
    let fixture = setup_with_interval("rejected-delete", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    assert!(
        fixture
            .service
            .delete_downloader(fixture.downloader_id)
            .await
            .expect("delete")
    );
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "deleting must attempt one login"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "deleting must release the old downloader"
    );
}

#[tokio::test]
async fn user_endpoint_change_releases_old_after_rejected_background_login() {
    let fixture = setup_with_interval("rejected-endpoint", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    let new_mock = QbMock::new(0, 0);
    let new_addr = spawn_qb_mock(new_mock.clone()).await;
    let updated = fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                base_url: Some(format!("http://{new_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("downloader exists");
    assert_eq!(updated.id, fixture.downloader_id);
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "changing the endpoint must attempt one login on the old downloader"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "changing the endpoint must release the old downloader"
    );
}

/// 改走以后，旧地址晚到的“被拒绝”不能留到改回来的那天。
#[tokio::test]
async fn returning_to_a_used_address_logs_in_again() {
    let fixture = setup_with_interval("return-address", Duration::from_millis(5), 0, 0).await;
    let other = spawn_qb_mock(QbMock::new(0, 0)).await;
    let move_to = async |base_url: String| {
        let patch = DownloaderPatch {
            base_url: Some(base_url),
            ..DownloaderPatch::default()
        };
        fixture
            .service
            .update_downloader(fixture.downloader_id, &patch)
            .await
            .expect("update")
            .expect("downloader exists");
    };
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    move_to(format!("http://{other}")).await;
    fixture
        .harness
        .http
        .downloader_controls()
        .state(&fixture.record)
        .mark_credentials_rejected();
    move_to(fixture.record.base_url.clone()).await;
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[tokio::test]
async fn user_deactivate_downloader_releases_after_rejected_background_login() {
    let fixture = setup_with_interval("rejected-deactivate", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                is_active: Some(false),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("deactivate")
        .expect("downloader exists");
    fixture.service.tick().await.expect("release deactivated");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "deactivating must attempt one login"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "deactivating must release the limit"
    );
}

#[tokio::test]
async fn user_kind_change_releases_old_after_rejected_background_login() {
    let fixture = setup_with_interval("rejected-kind-change", Duration::from_millis(5), 0, 0).await;
    let tr_mock = TrMock::new(json!({
        "version": "4.0.6",
        "speed-limit-up": 0,
        "speed-limit-up-enabled": false,
        "speed-limit-down": 0,
        "speed-limit-down-enabled": false,
        "alt-speed-up": 0,
        "alt-speed-down": 0,
        "alt-speed-enabled": false
    }));
    let tr_addr = spawn_transmission_mock(tr_mock.clone()).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                kind: Some(DownloaderKind::Transmission),
                base_url: Some(format!("http://{tr_addr}")),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("kind update")
        .expect("downloader exists");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "changing kind must attempt one login on the old downloader"
    );
    assert_eq!(
        fixture.mock.state().regular_up,
        0,
        "changing kind must release the old downloader"
    );
    fixture.service.tick().await.expect("apply new kind");
    assert_eq!(
        tr_mock.state().session["speed-limit-up-enabled"],
        json!(true),
        "the new kind must apply the limit normally"
    );
}

#[tokio::test]
async fn user_config_change_retries_rejected_login_once() {
    let fixture =
        setup_with_interval("rejected-config-change", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    fixture
        .service
        .update_config(enabled_config(12_000, 256))
        .await
        .expect("change config");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "changing config must attempt one login"
    );
    fixture.service.tick().await.expect("next tick");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "background must reuse the session after the user action"
    );
}

#[tokio::test]
async fn user_open_downloads_page_recovers_after_rejected_login() {
    let fixture =
        setup_with_interval("rejected-open-downloads", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    reject_background_login(&fixture).await;
    fixture.mock.state().password = "{{SECRET_8n4pe5mg}}".to_owned();
    let user = fixture
        .harness
        .users
        .create(&NewUser {
            name: "viewer".to_owned(),
            email: None,
            hashed_password: None,
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("user creates");
    fixture
        .harness
        .downloads
        .list_live_downloads(
            &user,
            &LiveDownloadQuery {
                downloader_id: Some(fixture.downloader_id),
                status: None,
                page: 1,
                page_size: 20,
                retry_auth: false,
            },
        )
        .await
        .expect("downloads page");
    assert_eq!(
        fixture.mock.state().login_requests,
        2,
        "default polling must not retry rejected credentials"
    );
    fixture
        .service
        .tick()
        .await
        .expect("background after default page");
    assert_eq!(
        fixture.mock.state().login_requests,
        2,
        "background must keep respecting the rejected marker"
    );
    let forbidden = fixture
        .harness
        .downloads
        .list_live_downloads(
            &user,
            &LiveDownloadQuery {
                downloader_id: Some(fixture.downloader_id),
                status: None,
                page: 1,
                page_size: 20,
                retry_auth: true,
            },
        )
        .await;
    assert!(
        matches!(forbidden, Err(omni_engine::DownloadError::Forbidden(_))),
        "non-superuser must not be allowed to force retry_auth: {forbidden:?}"
    );
    assert_eq!(
        fixture.mock.state().login_requests,
        2,
        "rejected non-superuser retry_auth must not attempt login"
    );
    let admin = fixture.harness.admin().await;
    fixture
        .harness
        .downloads
        .list_live_downloads(
            &admin,
            &LiveDownloadQuery {
                downloader_id: Some(fixture.downloader_id),
                status: None,
                page: 1,
                page_size: 20,
                retry_auth: true,
            },
        )
        .await
        .expect("superuser explicit retry page");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "superuser retry_auth=true must clear the marker and attempt one login"
    );
    fixture
        .service
        .tick()
        .await
        .expect("background after retry");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "background must reuse the session from the explicit retry"
    );
}

#[tokio::test]
async fn login_5xx_keeps_retrying_without_rejection() {
    let fixture = setup_with_interval("login-5xx", Duration::from_millis(5), 0, 0).await;
    fixture.mock.state().password = "wrong-password".to_owned();
    fixture.mock.state().fail_login_status = Some(503);
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("first tick");
    assert_eq!(fixture.mock.state().login_requests, 1);
    let status = fixture.service.status().await.expect("status");
    assert_eq!(
        status.downloaders[0].upload.diagnostic.as_deref(),
        Some("check_failed"),
        "5xx is a transport failure, not a rejected login"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    fixture.service.tick().await.expect("second tick");
    assert_eq!(
        fixture.mock.state().login_requests,
        2,
        "5xx must still retry on the normal backoff"
    );
    fixture.mock.state().fail_login_status = None;
    tokio::time::sleep(Duration::from_millis(60)).await;
    fixture.service.tick().await.expect("third tick");
    assert_eq!(fixture.mock.state().login_requests, 3);
    tokio::time::sleep(Duration::from_millis(70)).await;
    fixture.service.tick().await.expect("fourth tick");
    assert_eq!(
        fixture.mock.state().login_requests,
        3,
        "after the real 401 the marker must stop further background logins"
    );
}

#[tokio::test]
async fn cookie_rotation_relogins_once_and_keeps_throttling() {
    let fixture = setup_with_interval("cookie-rotation", Duration::from_millis(5), 0, 0).await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    assert_eq!(fixture.mock.state().login_requests, 1);

    fixture.mock.state().cookie = "restarted-session".to_owned();
    tokio::time::sleep(Duration::from_millis(30)).await;
    fixture
        .service
        .tick()
        .await
        .expect("relogin after rotation");
    assert_eq!(fixture.mock.state().login_requests, 2);
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
    let status = fixture.service.status().await.expect("status");
    assert_ne!(
        status.downloaders[0].upload.diagnostic.as_deref(),
        Some("login_rejected")
    );
}

#[tokio::test]
async fn banned_login_403_is_rejected_and_recovers_after_expiry() {
    let fixture = setup_with_interval("banned-login", Duration::from_millis(5), 0, 0).await;
    {
        let mut state = fixture.mock.state();
        state.failed_logins = 5;
        state.banned_until = Some(Instant::now() + Duration::from_secs(3_600));
        state.ban_duration = Duration::from_secs(3_600);
    }
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("banned login fails");
    assert_eq!(fixture.mock.state().login_requests, 1);
    let status = fixture.service.status().await.expect("status");
    assert_eq!(
        status.downloaders[0].upload.diagnostic.as_deref(),
        Some("login_rejected")
    );
    wait_check().await;
    fixture.service.tick().await.expect("background retry");
    assert_eq!(
        fixture.mock.state().login_requests,
        1,
        "403 banned must not be retried by background"
    );

    fixture.mock.state().banned_until = Some(Instant::now() - Duration::from_secs(1));
    let result = fixture
        .harness
        .downloads
        .test_downloader(fixture.downloader_id)
        .await
        .expect("test connection");
    assert!(
        result.ok,
        "ban expiry must allow recovery: {}",
        result.message
    );
    assert_eq!(fixture.mock.state().login_requests, 2);
    wait_check().await;
    fixture.service.tick().await.expect("background resumes");
    assert_eq!(fixture.mock.state().regular_up, TARGET_UP);
}

#[test]
fn rejected_login_is_visible_in_logs_and_test_result() {
    let logs = install_global_logs();
    let thread = std::thread::current().id();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let fixture = setup_with_interval("rejected-log", Duration::from_millis(5), 0, 0).await;
        fixture.mock.state().password = "wrong-password".to_owned();
        fixture
            .service
            .update_config(enabled_config(10_000, 256))
            .await
            .expect("enable");
        wan_session(&fixture, 8_000_000);
        fixture.service.tick().await.expect("first failure");
        let result = fixture
            .harness
            .downloads
            .test_downloader(fixture.downloader_id)
            .await
            .expect("test connection");
        assert!(!result.ok);
        assert_eq!(
            result.message,
            "下载器登录被拒绝：账号密码错误、输错次数太多被暂时封禁，或下载器不允许从这个地址访问"
        );
        let preflight = fixture
            .service
            .preflight(Some(vec![fixture.downloader_id]))
            .await
            .expect("preflight");
        assert_eq!(
            preflight[0].error,
            Some("login_rejected"),
            "preflight status must expose the rejected login"
        );
        let warned =
            logs.lock()
                .expect("logs lock")
                .iter()
                .any(|(event_thread, level, message)| {
                    *event_thread == thread
                        && *level == tracing::Level::WARN
                        && message.contains("playback throttle downloader failed")
                        && message.contains("login rejected: qBittorrent login returned HTTP 401")
                });
        assert!(warned, "background failure log must say login rejected");
    });
}

#[tokio::test]
async fn in_flight_qb_login_failure_does_not_mark_replaced_credentials() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.gate.hold.store(true, Ordering::SeqCst);
    let service = fixture.service.clone();
    let tick = tokio::spawn(async move { service.tick().await });
    fixture.mock.gate.started.notified().await;
    fixture.mock.state().password = "new-password".to_owned();
    fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                password: Some(Some("new-password".to_owned())),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("password update");
    fixture.mock.gate.release.notify_one();
    tick.await.expect("join").expect("old tick");
    let logins = fixture.mock.state().login_requests;
    fixture.service.tick().await.expect("new tick");
    assert_eq!(
        fixture.mock.state().login_requests,
        logins + 1,
        "the new password must get its own login attempt"
    );
    assert_four(&fixture, TARGET_UP, TARGET_UP, 0, 0);
}

#[tokio::test]
async fn in_flight_qb_login_success_does_not_seed_replaced_session() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.gate.hold.store(true, Ordering::SeqCst);
    let service = fixture.service.clone();
    let tick = tokio::spawn(async move { service.tick().await });
    fixture.mock.gate.started.notified().await;
    fixture
        .service
        .update_downloader(
            fixture.downloader_id,
            &DownloaderPatch {
                password: Some(Some("new-password".to_owned())),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("password update");
    fixture.mock.gate.release.notify_one();
    tick.await.expect("join").expect("old tick");
    let record = fixture
        .harness
        .downloaders
        .get_by_id(fixture.downloader_id)
        .await
        .expect("downloader record")
        .expect("downloader exists");
    let controls = fixture.harness.http.downloader_controls();
    assert!(
        controls.state(&record).qb_cookie().is_none(),
        "the old login cookie must stay on the replaced state"
    );
}

#[tokio::test]
async fn in_flight_transmission_request_does_not_affect_new_password() {
    for old_password_works in [true, false] {
        check_in_flight_transmission(old_password_works).await;
    }
}

async fn check_in_flight_transmission(old_password_works: bool) {
    let (harness, mock, downloader_id, tracker, service) = setup_transmission(
        "tr-in-flight-handshake",
        json!({
            "version": "4.0.6",
            "speed-limit-up": 0,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 0,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 0,
            "alt-speed-enabled": false
        }),
    )
    .await;
    service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    tracker.report("wan", "8.8.8.8".parse().expect("ip"), Some(8_000_000));
    mock.gate.hold.store(true, Ordering::SeqCst);
    let tick_service = service.clone();
    let tick = tokio::spawn(async move { tick_service.tick().await });
    mock.gate.started.notified().await;
    let new_password = || "Basic YWRtaW46bmV3LXBhc3N3b3Jk".to_owned();
    if !old_password_works {
        mock.state().authorization = new_password();
    }
    service
        .update_downloader(
            downloader_id,
            &DownloaderPatch {
                password: Some(Some("new-password".to_owned())),
                ..DownloaderPatch::default()
            },
        )
        .await
        .expect("password update");
    mock.gate.release.notify_one();
    tick.await.expect("join").expect("old tick");
    assert_eq!(mock.state().set_arguments.is_empty(), !old_password_works);
    let record = harness
        .downloaders
        .get_by_id(downloader_id)
        .await
        .expect("downloader record")
        .expect("downloader exists");
    assert!(
        harness
            .http
            .downloader_controls()
            .state(&record)
            .tr_session_id()
            .is_none(),
        "the old handshake must not seed the replaced state"
    );
    mock.state().authorization = new_password();
    service.tick().await.expect("new tick");
    assert_eq!(
        mock.state().session["speed-limit-up"],
        json!(8_739),
        "the new password must apply the limit"
    );
}

#[tokio::test]
async fn restart_failure_reports_ledger_target() {
    let fixture = setup().await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.service.tick().await.expect("apply");
    assert_eq!(
        repo_state(&fixture).await.expect("ledger").ledgers[0].written,
        vec![TARGET_UP]
    );
    fixture.mock.state().fail_transfer_info = true;
    let restarted = restart_service(&fixture);
    restarted.tick().await.expect("restart check fails");
    let status = restarted.status().await.expect("status");
    assert!(status.downloaders[0].active);
    assert_eq!(
        status.downloaders[0].upload.applied_limit_bytes,
        Some(i64::try_from(TARGET_UP).expect("fits"))
    );
}

#[tokio::test]
async fn ended_playback_without_ledger_clears_stale_diagnostic() {
    let fixture = setup().await;
    let other = QbMock::new(0, 0);
    add_qb_downloader(&fixture.harness, other.clone(), "other").await;
    fixture
        .service
        .update_config(enabled_config(10_000, 256))
        .await
        .expect("enable");
    wan_session(&fixture, 8_000_000);
    fixture.mock.state().fail_transfer_info = true;
    fixture.service.tick().await.expect("failed check");
    assert!(repo_state(&fixture).await.is_none());
    assert!(
        other.state().regular_up > 0,
        "the other downloader must hold a ledger"
    );
    let status = fixture.service.status().await.expect("status");
    let first = status
        .downloaders
        .iter()
        .find(|downloader| downloader.downloader_id == fixture.downloader_id)
        .expect("first downloader");
    assert_eq!(first.upload.diagnostic.as_deref(), Some("check_failed"));
    other.state().fail_set_preferences = true;
    fixture.tracker.clear();
    fixture.service.tick().await.expect("cooldown starts");
    // 等 5 秒冷却自然到期，下一次 tick 才会把目标切成释放并清掉旧诊断。
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    fixture.service.tick().await.expect("playback ends");
    assert_eq!(
        all_states(&fixture.harness).await.len(),
        1,
        "the other downloader must keep its ledger"
    );
    let status = fixture.service.status().await.expect("status");
    let first = status
        .downloaders
        .iter()
        .find(|downloader| downloader.downloader_id == fixture.downloader_id)
        .expect("first downloader");
    assert_eq!(
        first.upload.diagnostic, None,
        "ended playback must drop the stale failure diagnostic even while another downloader keeps a ledger"
    );
}
