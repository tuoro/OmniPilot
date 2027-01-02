//! 全局限速原语（qBittorrent / Transmission）的 mock HTTP 集成测试。
//!
//! 覆盖：qBittorrent 常规/备用限速走 `app/preferences`/`app/setPreferences`、
//! 1024 字节量化；Transmission 常规/备用 1000 字节单位与禁用预设保留；
//! 两者均绝不调用 qB `toggleSpeedLimitsMode` / 写 Transmission `alt-speed-enabled`。

mod support;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use omni_clients::{
    ClientError, DownloaderDriver, HttpClient, QB_TCP_OVERHEAD_NOT_LIMITED, QB_UTP_RATE_NOT_LIMITED,
};
use omni_core::SpeedLimit;
use omni_storage::{DownloaderKind, DownloaderRecord};
use serde_json::{Value, json};
use support::{MockRequest, MockResponse, MockServer};

fn record(kind: DownloaderKind, base_url: &str) -> DownloaderRecord {
    DownloaderRecord {
        id: 7,
        name: "mock".to_owned(),
        kind,
        base_url: base_url.to_owned(),
        username: Some("admin".to_owned()),
        password: Some("throttle-secret".to_owned()),
        default_save_path: None,
        default_category: None,
        default_tags: vec![],
        path_mappings: vec![],
        is_default: false,
        is_active: true,
        timeout_secs: 5,
        created_at: 0,
        updated_at: 0,
    }
}

fn driver(kind: DownloaderKind, base_url: &str) -> DownloaderDriver {
    let http = HttpClient::new(8, 4).expect("http client");
    DownloaderDriver::from_record(http, &record(kind, base_url)).expect("driver")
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

fn qb_handler(request: &MockRequest) -> MockResponse {
    match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/app/preferences" => MockResponse::json(
            200,
            json!({
                "limit_utp_rate": true,
                "limit_tcp_overhead": true,
                "dl_limit": 0,
                "up_limit": 4096,
                "alt_dl_limit": 1024,
                "alt_up_limit": 2048
            }),
        ),
        "/api/v2/transfer/info" => MockResponse::json(
            200,
            json!({
                "up_info_speed": 111,
                "dl_info_speed": 222,
                "up_rate_limit": 4096,
                "dl_rate_limit": 0
            }),
        ),
        "/api/v2/transfer/speedLimitsMode" => MockResponse::text(200, "0"),
        "/api/v2/app/setPreferences" => {
            let form = form_map(&request.body);
            assert!(
                form.contains_key("json"),
                "setPreferences must carry json form field"
            );
            MockResponse::text(200, "")
        }
        _ => MockResponse::text(404, "Not Found"),
    }
}

#[tokio::test]
async fn qb_snapshot_reads_both_limit_sets_from_preferences() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let snapshot = client.transfer_snapshot().await.expect("snapshot");
    assert_eq!(
        snapshot.upload.regular,
        SpeedLimit {
            bytes: 4096,
            enabled: true
        }
    );
    assert_eq!(
        snapshot.download.regular,
        SpeedLimit {
            bytes: 0,
            enabled: false
        }
    );
    assert_eq!(
        snapshot.upload.alt,
        SpeedLimit {
            bytes: 2048,
            enabled: true
        }
    );
    assert_eq!(
        snapshot.download.alt,
        SpeedLimit {
            bytes: 1024,
            enabled: true
        }
    );
    assert_eq!(snapshot.upload.speed_bps, 111);
    assert_eq!(snapshot.download.speed_bps, 222);
    assert!(snapshot.bypass_risks.is_empty());
    assert_eq!(
        server.paths(),
        vec![
            "/api/v2/auth/login",
            "/api/v2/transfer/info",
            "/api/v2/app/preferences",
            "/api/v2/transfer/speedLimitsMode"
        ]
    );
}

#[tokio::test]
async fn qb_preflight_reports_risks_without_writing_preferences() {
    let server = MockServer::start(|request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/app/preferences" => MockResponse::json(
            200,
            json!({
                "limit_utp_rate": false,
                "limit_tcp_overhead": false,
                "dl_limit": 0,
                "up_limit": 0,
                "alt_dl_limit": 0,
                "alt_up_limit": 0
            }),
        ),
        "/api/v2/transfer/info" => MockResponse::json(
            200,
            json!({"up_info_speed": 0, "dl_info_speed": 0, "up_rate_limit": 0, "dl_rate_limit": 0}),
        ),
        "/api/v2/transfer/speedLimitsMode" => MockResponse::text(200, "0"),
        _ => MockResponse::text(404, "Not Found"),
    })
    .await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let snapshot = client.transfer_snapshot().await.expect("snapshot");
    assert!(
        snapshot
            .bypass_risks
            .contains(&QB_UTP_RATE_NOT_LIMITED.to_owned())
    );
    assert!(
        snapshot
            .bypass_risks
            .contains(&QB_TCP_OVERHEAD_NOT_LIMITED.to_owned())
    );
    assert_eq_no_writes(&server);
}

fn assert_eq_no_writes(server: &MockServer) {
    assert!(server.requests().iter().all(|request| {
        !request.path.contains("setPreferences")
            && !request.path.contains("transfer/set")
            && !request.path.contains("toggleSpeedLimitsMode")
    }));
}

#[tokio::test]
async fn qb_set_limits_writes_four_channels_in_one_request_and_quantizes_1024() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let mut writes = [None; 4];
    writes[0] = Some(SpeedLimit {
        bytes: 2_000_000,
        enabled: true,
    });
    writes[1] = Some(SpeedLimit {
        bytes: 0,
        enabled: false,
    });
    writes[2] = Some(SpeedLimit {
        bytes: 4096,
        enabled: true,
    });
    writes[3] = Some(SpeedLimit {
        bytes: 0,
        enabled: false,
    });
    client
        .set_global_transfer_limits(writes)
        .await
        .expect("set preferences");
    let requests = server.requests();
    let writes: Vec<&MockRequest> = requests
        .iter()
        .filter(|request| request.path == "/api/v2/app/setPreferences")
        .collect();
    assert_eq!(writes.len(), 1);
    let form = form_map(&writes[0].body);
    let payload: Value = serde_json::from_str(&form["json"]).expect("json payload");
    // 客户端在写入边界按 1024 量化并封顶（引擎已量化一次，幂等）。
    assert_eq!(
        payload,
        json!({
            "up_limit": 1_999_872,
            "dl_limit": 0,
            "alt_up_limit": 4096,
            "alt_dl_limit": 0
        })
    );
    assert_eq!(
        client.quantize_limit(2_000_000),
        1_999_872,
        "qB quantization must use 1024-byte KiB"
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.path.contains("transfer/set")
                && !request.path.contains("toggleSpeedLimitsMode")),
        "must never use mode-dependent transfer endpoints"
    );
}

#[tokio::test]
async fn qb_set_limits_only_writes_requested_channels() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let mut writes = [None; 4];
    writes[0] = Some(SpeedLimit {
        bytes: 4096,
        enabled: true,
    });
    client
        .set_global_transfer_limits(writes)
        .await
        .expect("set upload only");
    let body = &server.requests()[1].body;
    let form = form_map(body);
    let payload: Value = serde_json::from_str(&form["json"]).expect("json");
    assert_eq!(payload, json!({"up_limit": 4096}));
}

fn tr_handler(
    session: Value,
    stats: Value,
) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static {
    let session = std::sync::Arc::new(std::sync::Mutex::new(session));
    move |request: &MockRequest| {
        if request.path != "/transmission/rpc" {
            return MockResponse::text(404, "Not Found");
        }
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        let method = payload["method"].as_str().unwrap_or_default();
        let arguments = payload
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match method {
            "session-get" => {
                let session = session.lock().expect("session lock").clone();
                MockResponse::json(200, json!({"result": "success", "arguments": session}))
            }
            "session-set" => {
                let mut guard = session.lock().expect("session lock");
                if let (Some(session), Some(object)) =
                    (guard.as_object_mut(), arguments.as_object())
                {
                    for (key, value) in object {
                        session.insert(key.clone(), value.clone());
                    }
                }
                MockResponse::json(200, json!({"result": "success", "arguments": {}}))
            }
            "session-stats" => {
                MockResponse::json(200, json!({"result": "success", "arguments": stats}))
            }
            _ => MockResponse::json(200, json!({"result": "success", "arguments": {}})),
        }
    }
}

#[tokio::test]
async fn transmission_snapshot_uses_decimal_kb_and_alt_zero_means_stop() {
    let server = MockServer::start(tr_handler(
        json!({
            "version": "4.0.6",
            "speed-limit-up": 512,
            "speed-limit-up-enabled": true,
            "speed-limit-down": 999,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 200,
            "alt-speed-enabled": true,
            "utp-enabled": true
        }),
        json!({"uploadSpeed": 12345, "downloadSpeed": 67890}),
    ))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    let snapshot = client.transfer_snapshot().await.expect("snapshot");
    assert_eq!(
        snapshot.upload.regular,
        SpeedLimit {
            bytes: 512_000,
            enabled: true
        }
    );
    assert_eq!(
        snapshot.download.regular,
        SpeedLimit {
            bytes: 999_000,
            enabled: false
        }
    );
    assert_eq!(
        snapshot.upload.alt,
        SpeedLimit {
            bytes: 0,
            enabled: true
        },
        "Transmission alt 0 is a stop cap, not unlimited"
    );
    assert_eq!(snapshot.upload.alt.limit_cap(), Some(0));
    assert_eq!(snapshot.utp_rate_limited, None);
    assert_eq!(
        snapshot.download.alt,
        SpeedLimit {
            bytes: 200_000,
            enabled: true
        }
    );
    assert!(snapshot.bypass_risks.is_empty());
    assert_eq!(snapshot.upload.speed_bps, 12345);
    assert_eq!(snapshot.download.speed_bps, 67890);
    assert_eq!(client.quantize_limit(8_739_840), 8_739_000);
    let methods: Vec<String> = server
        .requests()
        .iter()
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .filter_map(|payload| payload["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(methods, vec!["session-stats", "session-get"]);
}

#[tokio::test]
async fn transmission_set_limits_writes_decimal_kb_and_preserves_disabled_presets() {
    let server = MockServer::start(tr_handler(
        json!({
            "version": "4.0.6",
            "speed-limit-up": 500,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 800,
            "speed-limit-down-enabled": false,
            "alt-speed-enabled": false
        }),
        json!({"uploadSpeed": 0, "downloadSpeed": 0}),
    ))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    let mut writes = [None; 4];
    writes[0] = Some(SpeedLimit {
        bytes: 8_739_840,
        enabled: true,
    });
    writes[1] = Some(SpeedLimit {
        bytes: 1_500,
        enabled: true,
    });
    writes[2] = Some(SpeedLimit {
        bytes: 100_000,
        enabled: true,
    });
    writes[3] = Some(SpeedLimit {
        bytes: 200_000,
        enabled: true,
    });
    client
        .set_global_transfer_limits(writes)
        .await
        .expect("set limits");
    let mut writes = [None; 4];
    writes[0] = Some(SpeedLimit {
        bytes: 500_000,
        enabled: false,
    });
    writes[2] = Some(SpeedLimit {
        bytes: 0,
        enabled: true,
    });
    client
        .set_global_transfer_limits(writes)
        .await
        .expect("restore upload preset");
    let session_sets: Vec<Value> = server
        .requests()
        .iter()
        .filter(|request| request.path == "/transmission/rpc")
        .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
        .filter(|payload| payload["method"] == "session-set")
        .map(|payload| payload["arguments"].clone())
        .collect();
    assert_eq!(session_sets.len(), 2);
    assert_eq!(
        session_sets[0],
        json!({
            "speed-limit-up-enabled": true,
            "speed-limit-up": 8739,
            "speed-limit-down-enabled": true,
            "speed-limit-down": 1,
            "alt-speed-up": 100,
            "alt-speed-down": 200
        }),
        "decimal kB floor, non-zero at least 1 kB/s"
    );
    assert_eq!(
        session_sets[1],
        json!({
            "speed-limit-up-enabled": false,
            "speed-limit-up": 500,
            "alt-speed-up": 0
        }),
        "disabled preset value and flag preserved; alt 0 writes stop"
    );
    assert!(
        server.requests().iter().all(|request| {
            !String::from_utf8_lossy(&request.body).contains("alt-speed-enabled")
        })
    );
}

#[test]
fn quantization_units_are_decimal_and_binary() {
    let http = HttpClient::new(8, 4).expect("http");
    let qb = DownloaderDriver::from_record(
        http.clone(),
        &record(DownloaderKind::Qbittorrent, "http://127.0.0.1:1"),
    )
    .expect("qb");
    let tr = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Transmission, "http://127.0.0.1:1"),
    )
    .expect("tr");
    assert_eq!(qb.quantize_limit(0), 0);
    assert_eq!(qb.quantize_limit(1), 1024);
    assert_eq!(qb.quantize_limit(2_000_000), 1_999_872);
    assert_eq!(qb.quantize_limit(u64::MAX), 2_147_482_624);
    assert_eq!(tr.quantize_limit(0), 0);
    assert_eq!(tr.quantize_limit(1), 1000);
    assert_eq!(tr.quantize_limit(8_739_840), 8_739_000);
}

#[tokio::test]
async fn qb_snapshot_errors_are_surfaced() {
    let server = MockServer::start(|request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/transfer/info" => MockResponse::json(
            200,
            json!({"up_info_speed": 0, "dl_info_speed": 0, "up_rate_limit": 0, "dl_rate_limit": 0}),
        ),
        "/api/v2/app/preferences" => MockResponse::text(500, "boom"),
        _ => MockResponse::text(404, "Not Found"),
    })
    .await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let error = client
        .transfer_snapshot()
        .await
        .expect_err("snapshot fails");
    assert!(matches!(error, ClientError::Status { status: 500, .. }));
}

#[tokio::test]
async fn transmission_snapshot_errors_are_surfaced() {
    let server = MockServer::start(|request: &MockRequest| {
        if request.path == "/transmission/rpc" {
            MockResponse::text(500, "boom")
        } else {
            MockResponse::text(404, "Not Found")
        }
    })
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    let error = client
        .transfer_snapshot()
        .await
        .expect_err("snapshot fails");
    assert!(matches!(error, ClientError::Status { status: 500, .. }));
}

#[tokio::test]
async fn transmission_3_00_real_session_stats_speeds_parse() {
    let server = MockServer::start(tr_handler(
        json!({
            "version": "3.00",
            "speed-limit-up": 0,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 0,
            "speed-limit-down-enabled": false,
            "alt-speed-up": 0,
            "alt-speed-down": 0
        }),
        json!({"uploadSpeed": 12345.0, "downloadSpeed": 67890.0}),
    ))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    let snapshot = client.transfer_snapshot().await.unwrap_or_else(|error| {
        panic!("Transmission 3.00 serializes session-stats speeds as reals: {error:?}")
    });
    assert_eq!(snapshot.upload.speed_bps, 12345);
    assert_eq!(snapshot.download.speed_bps, 67890);
}

#[derive(Default)]
struct QbAuthState {
    /// 5.x 之前密码错误返回 `200 Fails.`，之后返回 `401`。
    legacy: bool,
    password: String,
    cookie: String,
    failed_logins: u32,
    banned_until: Option<std::time::Instant>,
    ban_duration: std::time::Duration,
    login_requests: usize,
}

fn qb_auth_handler(
    state: &std::sync::Arc<std::sync::Mutex<QbAuthState>>,
    request: &MockRequest,
) -> MockResponse {
    let mut guard = state.lock().expect("qb auth lock");
    if request.path == "/api/v2/auth/login" {
        guard.login_requests += 1;
        let now = std::time::Instant::now();
        if let Some(until) = guard.banned_until {
            if now < until {
                return MockResponse::text(
                    403,
                    "Your IP address has been banned after too many failed authentication attempts.",
                );
            }
            guard.banned_until = None;
            guard.failed_logins = 0;
        }
        let form = form_map(&request.body);
        let ok = form.get("username").map(String::as_str) == Some("admin")
            && form.get("password").map(String::as_str) == Some(guard.password.as_str());
        if !ok {
            guard.failed_logins += 1;
            if guard.failed_logins >= 5 {
                guard.banned_until = Some(now + guard.ban_duration);
            }
            return if guard.legacy {
                MockResponse::text(200, "Fails.")
            } else {
                MockResponse::text(401, "Unauthorized")
            };
        }
        guard.failed_logins = 0;
        return MockResponse::text(200, "Ok.").header(
            "Set-Cookie",
            &format!("SID={}; HttpOnly; Path=/", guard.cookie),
        );
    }
    let expected = format!("SID={}", guard.cookie);
    if request.headers.get("cookie").map(String::as_str) != Some(expected.as_str()) {
        return MockResponse::text(403, "Forbidden");
    }
    match request.path.as_str() {
        "/api/v2/app/version" => MockResponse::text(200, "v5.3.2"),
        "/api/v2/transfer/info" => MockResponse::json(
            200,
            json!({
                "up_info_speed": 111,
                "dl_info_speed": 222,
                "up_rate_limit": 4096,
                "dl_rate_limit": 0
            }),
        ),
        "/api/v2/app/preferences" => MockResponse::json(
            200,
            json!({
                "limit_utp_rate": true,
                "limit_tcp_overhead": true,
                "dl_limit": 0,
                "up_limit": 4096,
                "alt_dl_limit": 0,
                "alt_up_limit": 0
            }),
        ),
        "/api/v2/transfer/speedLimitsMode" => MockResponse::text(200, "0"),
        "/api/v2/app/setPreferences" => MockResponse::text(200, ""),
        _ => MockResponse::text(404, "Not Found"),
    }
}

#[tokio::test]
async fn qb_background_stops_rejected_login_and_user_path_recovers() {
    for legacy in [false, true] {
        check_qb_rejected_login(legacy).await;
    }
}

async fn check_qb_rejected_login(legacy: bool) {
    let state = std::sync::Arc::new(std::sync::Mutex::new(QbAuthState {
        legacy,
        password: "wrong".to_owned(),
        cookie: "sid-1".to_owned(),
        ban_duration: std::time::Duration::from_secs(3600),
        ..QbAuthState::default()
    }));
    let handler_state = std::sync::Arc::clone(&state);
    let server = MockServer::start(move |request| qb_auth_handler(&handler_state, request)).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let record = record(DownloaderKind::Qbittorrent, &server.base_url());
    let controls = http.downloader_controls();
    let background =
        DownloaderDriver::from_record_without_breaker(http.clone(), &record).expect("driver");
    let user = DownloaderDriver::from_record(http, &record).expect("driver");

    let error = background
        .transfer_snapshot()
        .await
        .expect_err("wrong password must fail");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert_eq!(state.lock().expect("lock").login_requests, 1);

    let error = background
        .transfer_snapshot()
        .await
        .expect_err("background must not retry");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert_eq!(
        state.lock().expect("lock").login_requests,
        1,
        "background must not send another login"
    );

    controls.state(&record).clear_credentials_rejected();
    let error = user
        .test_connection()
        .await
        .expect_err("user path must still attempt login");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert_eq!(state.lock().expect("lock").login_requests, 2);

    state.lock().expect("lock").password = "throttle-secret".to_owned();
    controls.state(&record).clear_credentials_rejected();
    let version = user.test_connection().await.expect("user path recovers");
    assert_eq!(version, "v5.3.2");
    assert_eq!(state.lock().expect("lock").login_requests, 3);

    let snapshot = background
        .transfer_snapshot()
        .await
        .expect("background resumes with the fresh cookie");
    assert_eq!(snapshot.upload.regular.bytes, 4096);
    assert_eq!(state.lock().expect("lock").login_requests, 3);

    state.lock().expect("lock").cookie = "sid-2".to_owned();
    background
        .transfer_snapshot()
        .await
        .expect("a successful login lets background log in again after the session expires");
    assert_eq!(state.lock().expect("lock").login_requests, 4);
}

#[tokio::test]
async fn qb_banned_login_403_maps_to_auth_rejected_until_expiry() {
    let state = std::sync::Arc::new(std::sync::Mutex::new(QbAuthState {
        password: "wrong".to_owned(),
        cookie: "sid-1".to_owned(),
        failed_logins: 4,
        ban_duration: std::time::Duration::from_secs(3600),
        ..QbAuthState::default()
    }));
    let handler_state = std::sync::Arc::clone(&state);
    let server = MockServer::start(move |request| qb_auth_handler(&handler_state, request)).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let qb_record = record(DownloaderKind::Qbittorrent, &server.base_url());
    let controls = http.downloader_controls();
    let user = DownloaderDriver::from_record(http, &qb_record).expect("driver");

    let error = user.test_connection().await.expect_err("fifth failure");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert!(
        error.to_string().contains("Unauthorized"),
        "401 reason must be kept: {error}"
    );
    assert!(state.lock().expect("lock").banned_until.is_some());

    controls.state(&qb_record).clear_credentials_rejected();
    let error = user.test_connection().await.expect_err("banned");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("HTTP 403"),
        "banned login must be visible: {error}"
    );
    assert!(
        message.contains("banned after too many failed authentication attempts"),
        "403 reason must be kept: {error}"
    );

    {
        let mut guard = state.lock().expect("lock");
        guard.banned_until = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        guard.password = "throttle-secret".to_owned();
    }
    controls.state(&qb_record).clear_credentials_rejected();
    let version = user.test_connection().await.expect("ban expiry recovers");
    assert_eq!(version, "v5.3.2");
}

#[derive(Default)]
struct TrAuthState {
    password: String,
    failed_auth: usize,
    banned: bool,
}

fn tr_auth_handler(
    state: &std::sync::Arc<std::sync::Mutex<TrAuthState>>,
    request: &MockRequest,
) -> MockResponse {
    use base64::Engine as _;
    let guard = state.lock().expect("tr auth lock");
    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("admin:{}", guard.password))
    );
    if request.headers.get("authorization").map(String::as_str) != Some(expected.as_str()) {
        let banned = guard.banned;
        drop(guard);
        state.lock().expect("tr auth lock").failed_auth += 1;
        return if banned {
            MockResponse::text(403, "Your IP address has been banned")
        } else {
            MockResponse::text(401, "Invalid username or password")
        };
    }
    if request
        .headers
        .get("x-transmission-session-id")
        .map(String::as_str)
        != Some("tr-session")
    {
        return MockResponse::text(409, "Conflict")
            .header("X-Transmission-Session-Id", "tr-session");
    }
    let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
    let method = payload["method"].as_str().unwrap_or_default();
    match method {
        "session-get" => MockResponse::json(
            200,
            json!({"result": "success", "arguments": {"version": "4.0.6"}}),
        ),
        "session-stats" => MockResponse::json(
            200,
            json!({"result": "success", "arguments": {"uploadSpeed": 111, "downloadSpeed": 222}}),
        ),
        "session-set" => MockResponse::json(200, json!({"result": "success", "arguments": {}})),
        _ => MockResponse::json(200, json!({"result": "success", "arguments": {}})),
    }
}

async fn assert_background_rejection_blocks_http(
    server: &MockServer,
    background_client: &DownloaderDriver,
) {
    let request_count_before = server.requests().len();
    let error = background_client
        .test_connection()
        .await
        .expect_err("background request must stay locally rejected");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert_eq!(
        server.requests().len(),
        request_count_before,
        "locally rejected background request must not make an HTTP call"
    );
}

#[tokio::test]
async fn transmission_only_real_success_clears_rejected_and_keeps_logs_single_line() {
    let response_queue = Arc::new(Mutex::new(VecDeque::<MockResponse>::new()));
    let queue_for_handler = Arc::clone(&response_queue);
    let server = MockServer::start(move |_request| {
        queue_for_handler
            .lock()
            .expect("response queue mutex lock")
            .pop_front()
            .unwrap_or_else(|| MockResponse::text(599, "unexpected extra HTTP request"))
    })
    .await;

    let http_client = HttpClient::new(8, 4).expect("HTTP client");
    let downloader_record = record(DownloaderKind::Transmission, &server.base_url());
    let controls = http_client.downloader_controls();
    let user_client = DownloaderDriver::from_record(http_client.clone(), &downloader_record)
        .expect("user-path driver");
    let background_client =
        DownloaderDriver::from_record_without_breaker(http_client, &downloader_record)
            .expect("background driver");
    let limits = [
        Some(SpeedLimit {
            bytes: 50_000,
            enabled: true,
        }),
        None,
        None,
        None,
    ];

    let push_response = |item: MockResponse| {
        response_queue
            .lock()
            .expect("response queue mutex lock")
            .push_back(item);
    };

    push_response(MockResponse::text(401, "invalid credentials"));
    let rejected_error = user_client
        .set_global_transfer_limits(limits)
        .await
        .expect_err("incorrect credentials must be rejected");
    assert!(matches!(rejected_error, ClientError::AuthRejected(_)));
    assert_background_rejection_blocks_http(&server, &background_client).await;

    for (http_status, upstream_body, expected_escape) in [
        (
            502,
            "proxy gateway failure\u{000D}\u{000A}forged-line",
            r"\r\nforged-line",
        ),
        (
            503,
            "temporarily unavailable\u{000A}retry-later",
            r"\nretry-later",
        ),
    ] {
        push_response(MockResponse::text(http_status, upstream_body));
        controls
            .state(&downloader_record)
            .clear_credentials_rejected();
        let status_error = user_client
            .set_global_transfer_limits(limits)
            .await
            .expect_err("non-success HTTP downloader response must fail");
        let status_text = status_error.to_string();
        assert!(
            status_text.contains(expected_escape) && !status_text.contains(['\r', '\n', '\t']),
            "status body must render as one log-safe line: {status_text:?}"
        );
    }

    push_response(MockResponse::json(
        200,
        json!({"result": "not-success\u{000D}\u{000A}forged-line", "arguments": {}}),
    ));
    let result_error = user_client
        .set_global_transfer_limits(limits)
        .await
        .expect_err("Transmission JSON result other than success must fail");
    assert!(matches!(result_error, ClientError::InvalidResponse(_)));
    assert!(!result_error.to_string().contains(['\r', '\n', '\t']));

    let requests_before_session_refresh = server.requests().len();
    response_queue
        .lock()
        .expect("response queue mutex lock")
        .extend([
            MockResponse::text(409, "refresh session required").header(
                "X-Transmission-Session-Id",
                "refreshed-transmission-session",
            ),
            MockResponse::json(200, json!({"result": "success", "arguments": {}})),
            MockResponse::json(200, json!({"result": "success", "arguments": {}})),
        ]);

    user_client
        .set_global_transfer_limits(limits)
        .await
        .expect("session-set after session-id refresh must succeed");
    background_client
        .set_global_transfer_limits(limits)
        .await
        .expect("background request runs after result=success clears rejection");

    let requests_after = server.requests();
    assert_eq!(
        requests_after.len() - requests_before_session_refresh,
        3,
        "one 409 handshake, one automatic retry, and one released background request expected"
    );
    assert_eq!(
        requests_after[requests_before_session_refresh + 1]
            .headers
            .get("x-transmission-session-id")
            .map(String::as_str),
        Some("refreshed-transmission-session")
    );
}

#[tokio::test]
async fn transmission_background_stops_rejected_auth_and_user_path_recovers() {
    let state = std::sync::Arc::new(std::sync::Mutex::new(TrAuthState {
        password: "wrong".to_owned(),
        ..TrAuthState::default()
    }));
    let handler_state = std::sync::Arc::clone(&state);
    let server = MockServer::start(move |request| tr_auth_handler(&handler_state, request)).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let record = record(DownloaderKind::Transmission, &server.base_url());
    let controls = http.downloader_controls();
    let background =
        DownloaderDriver::from_record_without_breaker(http.clone(), &record).expect("driver");
    let user = DownloaderDriver::from_record(http, &record).expect("driver");

    let error = background
        .transfer_snapshot()
        .await
        .expect_err("wrong password must fail");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert_eq!(state.lock().expect("lock").failed_auth, 1);

    let error = background
        .transfer_snapshot()
        .await
        .expect_err("background must not retry");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert_eq!(state.lock().expect("lock").failed_auth, 1);

    controls.state(&record).clear_credentials_rejected();
    let error = user
        .test_connection()
        .await
        .expect_err("user path must still attempt auth");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    assert!(
        error.to_string().contains("Invalid username or password"),
        "401 reason must be kept: {error}"
    );
    assert_eq!(state.lock().expect("lock").failed_auth, 2);

    state.lock().expect("lock").banned = true;
    controls.state(&record).clear_credentials_rejected();
    let error = user
        .test_connection()
        .await
        .expect_err("banned user path must fail");
    assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("HTTP 403") && message.contains("banned"),
        "403 reason must be kept: {error}"
    );
    assert_eq!(state.lock().expect("lock").failed_auth, 3);
    state.lock().expect("lock").banned = false;

    state.lock().expect("lock").password = "throttle-secret".to_owned();
    controls.state(&record).clear_credentials_rejected();
    let version = user.test_connection().await.expect("user path recovers");
    assert_eq!(version, "4.0.6");
    let snapshot = background
        .transfer_snapshot()
        .await
        .expect("background resumes");
    assert_eq!(snapshot.upload.speed_bps, 111);
    assert_eq!(state.lock().expect("lock").failed_auth, 3);
}

/// 更新密码和后台创建客户端可能交错：旧密码的客户端在新状态上被拒绝，新密码仍要能登录。
#[tokio::test]
async fn rejected_old_password_does_not_block_the_new_one() {
    let qb_state = std::sync::Arc::new(std::sync::Mutex::new(QbAuthState {
        password: "new-password".to_owned(),
        cookie: "sid-1".to_owned(),
        ban_duration: std::time::Duration::from_secs(3600),
        ..QbAuthState::default()
    }));
    let qb = MockServer::start(move |request| qb_auth_handler(&qb_state, request)).await;
    let tr_state = std::sync::Arc::new(std::sync::Mutex::new(TrAuthState {
        password: "new-password".to_owned(),
        ..TrAuthState::default()
    }));
    let tr = MockServer::start(move |request| tr_auth_handler(&tr_state, request)).await;
    for (kind, server) in [
        (DownloaderKind::Qbittorrent, &qb),
        (DownloaderKind::Transmission, &tr),
    ] {
        let http = HttpClient::new(8, 4).expect("http client");
        let old = record(kind, &server.base_url());
        let mut new = old.clone();
        new.password = Some("new-password".to_owned());
        let driver = |record| {
            DownloaderDriver::from_record_without_breaker(http.clone(), record).expect("driver")
        };
        let error = driver(&old).transfer_snapshot().await.expect_err("old");
        assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
        driver(&new).transfer_snapshot().await.expect("new");
    }
}

/// 地址更新后，按旧地址记录晚一步创建的客户端必须只写旧地址那份状态。
#[tokio::test]
async fn late_old_endpoint_client_does_not_reject_or_seed_the_new_endpoint() {
    for legacy in [false, true] {
        let old_state = std::sync::Arc::new(std::sync::Mutex::new(QbAuthState {
            legacy,
            password: "other-password".to_owned(),
            cookie: format!("old-cookie-{legacy}"),
            ban_duration: std::time::Duration::from_secs(3600),
            ..QbAuthState::default()
        }));
        let old_handler = std::sync::Arc::clone(&old_state);
        let old = MockServer::start(move |request| qb_auth_handler(&old_handler, request)).await;
        let new_state = std::sync::Arc::new(std::sync::Mutex::new(QbAuthState {
            legacy,
            password: "shared-password".to_owned(),
            cookie: format!("new-cookie-{legacy}"),
            ban_duration: std::time::Duration::from_secs(3600),
            ..QbAuthState::default()
        }));
        let new_handler = std::sync::Arc::clone(&new_state);
        let new = MockServer::start(move |request| qb_auth_handler(&new_handler, request)).await;
        let http = HttpClient::new(8, 4).expect("http client");
        let mut old_record = record(DownloaderKind::Qbittorrent, &old.base_url());
        old_record.password = Some("shared-password".to_owned());
        let mut new_record = old_record.clone();
        new_record.base_url = new.base_url();

        // 旧地址登录被拒（401 / legacy Fails.），不能把新地址标成被拒绝。
        let old_driver =
            DownloaderDriver::from_record(http.clone(), &old_record).expect("old driver");
        let error = old_driver
            .transfer_snapshot()
            .await
            .expect_err("old address rejects shared credentials");
        assert!(matches!(error, ClientError::AuthRejected(_)), "{error:?}");
        let new_background =
            DownloaderDriver::from_record_without_breaker(http.clone(), &new_record)
                .expect("new driver");
        new_background
            .transfer_snapshot()
            .await
            .expect("new endpoint must still log in");
        assert_eq!(
            new_state.lock().expect("lock").login_requests,
            1,
            "new endpoint must log in exactly once"
        );

        // 旧地址登录成功时，写下的 Cookie 也不能落到新地址的状态。
        old_state.lock().expect("lock").password = "shared-password".to_owned();
        http.downloader_controls()
            .state(&old_record)
            .clear_credentials_rejected();
        old_driver
            .transfer_snapshot()
            .await
            .expect("old address now accepts credentials");
        let new_user = DownloaderDriver::from_record(http, &new_record).expect("new user driver");
        new_user
            .test_connection()
            .await
            .expect("new endpoint keeps its own session");
        assert_eq!(
            new_state.lock().expect("lock").login_requests,
            1,
            "old address cookie must not replace the new endpoint session"
        );
    }
}

#[tokio::test]
async fn late_old_endpoint_failures_do_not_open_new_endpoint_circuit() {
    let old = MockServer::start(|request| {
        if request.path == "/api/v2/auth/login" {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=old; HttpOnly; Path=/")
        } else {
            MockResponse::text(500, "fail")
        }
    })
    .await;
    let new_state = std::sync::Arc::new(std::sync::Mutex::new(QbAuthState {
        password: "shared-password".to_owned(),
        cookie: "new-cookie".to_owned(),
        ban_duration: std::time::Duration::from_secs(3600),
        ..QbAuthState::default()
    }));
    let new_handler = std::sync::Arc::clone(&new_state);
    let new = MockServer::start(move |request| qb_auth_handler(&new_handler, request)).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let mut old_record = record(DownloaderKind::Qbittorrent, &old.base_url());
    old_record.password = Some("shared-password".to_owned());
    let mut new_record = old_record.clone();
    new_record.base_url = new.base_url();

    for _ in 0..5 {
        let driver = DownloaderDriver::from_record(http.clone(), &old_record).expect("old");
        assert!(driver.transfer_snapshot().await.is_err());
    }
    let new_driver = DownloaderDriver::from_record(http, &new_record).expect("new");
    new_driver
        .test_connection()
        .await
        .expect("old address circuit must not block the new endpoint");
}
