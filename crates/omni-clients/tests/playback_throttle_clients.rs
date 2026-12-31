//! 受控全局限速原语（qBittorrent / Transmission）的 mock HTTP 集成测试。
//!
//! 覆盖只读 preflight、限速读写、状态合并与批量 pause/resume；
//! 断言绝不调用 qB `toggleSpeedLimitsMode` / 写入 Transmission `alt-speed-enabled`。

mod support;

use std::collections::HashMap;

use omni_clients::{
    ClientError, DirectionLimitUpdate, DownloaderDriver, GlobalTransferLimits,
    GlobalTransferStatus, HttpClient, QB_ALT_SPEED_ENABLED, QB_TCP_OVERHEAD_NOT_LIMITED,
    QB_UTP_RATE_NOT_LIMITED, TR_ALT_SPEED_ENABLED,
};
use omni_storage::{DownloaderKind, DownloaderRecord};
use serde_json::{Value, json};
use support::{MockRequest, MockResponse, MockServer};

const HASH_A: &str = "0123456789abcdef0123456789abcdef01234567";
const HASH_B: &str = "fedcba9876543210fedcba9876543210fedcba98";
const HASH_MISSING: &str = "0000000000000000000000000000000000000000";
const TR_SESSION_ID: &str = "tr-throttle-session";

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
    url::form_urlencoded::parse(body).into_owned().collect()
}

fn rpc_payload(request: &MockRequest) -> Value {
    serde_json::from_slice(&request.body).expect("rpc json body")
}

fn rpc_method(request: &MockRequest) -> String {
    rpc_payload(request)["method"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn qb_handler(request: &MockRequest) -> MockResponse {
    match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/app/preferences" => MockResponse::json(
            200,
            json!({
                "limit_utp_rate": false,
                "limit_tcp_overhead": false,
                "dl_limit": 123_456,
                "up_limit": 0,
                "alt_dl_limit": 9_999,
                "alt_up_limit": -1
            }),
        ),
        "/api/v2/transfer/info" => MockResponse::json(
            200,
            json!({
                "up_info_speed": 111,
                "dl_info_speed": 222,
                "up_rate_limit": 0,
                "dl_rate_limit": 4096
            }),
        ),
        "/api/v2/transfer/setUploadLimit" | "/api/v2/transfer/setDownloadLimit" => {
            MockResponse::text(200, "Ok.")
        }
        "/api/v2/torrents/pause" | "/api/v2/torrents/resume" => {
            MockResponse::text(404, "Not Found")
        }
        "/api/v2/torrents/stop" | "/api/v2/torrents/start" => MockResponse::text(200, ""),
        _ => MockResponse::text(404, "Not Found"),
    }
}

#[tokio::test]
async fn qb_preflight_reports_bypass_risks_and_is_read_only() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let preflight = client.preflight_throttle().await.expect("preflight");
    assert_eq!(
        preflight.bypass_risks,
        vec![
            QB_UTP_RATE_NOT_LIMITED.to_owned(),
            QB_TCP_OVERHEAD_NOT_LIMITED.to_owned()
        ]
    );
    assert_eq!(preflight.download_limit_bytes, 123_456);
    assert!(preflight.download_limit_enabled);
    assert_eq!(preflight.upload_limit_bytes, 0);
    assert!(!preflight.upload_limit_enabled);
    assert_eq!(preflight.utp_rate_limited, Some(false));
    assert_eq!(preflight.tcp_overhead_limited, Some(false));
    assert_eq!(preflight.alt_speed_enabled, None);

    let requests = server.requests();
    assert_eq!(
        server.paths(),
        vec!["/api/v2/auth/login", "/api/v2/app/preferences"]
    );
    let preferences: Vec<&MockRequest> = requests
        .iter()
        .filter(|request| request.path == "/api/v2/app/preferences")
        .collect();
    assert_eq!(preferences.len(), 1);
    assert_eq!(preferences[0].method, "GET");
    assert!(preferences[0].body.is_empty());
    assert!(
        requests
            .iter()
            .all(|request| !request.path.contains("toggleSpeedLimitsMode")),
        "preflight must not toggle speed limits mode"
    );
}

#[tokio::test]
async fn qb_preflight_treats_non_positive_limits_as_unlimited() {
    let server = MockServer::start(|request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/app/preferences" => MockResponse::json(
            200,
            json!({
                "limit_utp_rate": true,
                "limit_tcp_overhead": true,
                "dl_limit": -1,
                "up_limit": 0,
                "alt_dl_limit": 1024,
                "alt_up_limit": 2048
            }),
        ),
        _ => MockResponse::text(404, "Not Found"),
    })
    .await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let preflight = client.preflight_throttle().await.expect("preflight");
    assert!(preflight.bypass_risks.is_empty());
    assert_eq!(preflight.download_limit_bytes, 0);
    assert!(!preflight.download_limit_enabled);
    assert_eq!(preflight.upload_limit_bytes, 0);
    assert!(!preflight.upload_limit_enabled);
    assert_eq!(preflight.utp_rate_limited, Some(true));
    assert_eq!(preflight.tcp_overhead_limited, Some(true));
}

#[tokio::test]
async fn qb_set_limits_posts_exact_byte_limits_without_toggling_speed_mode() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());

    let preflight = client.preflight_throttle().await.expect("preflight");
    assert!(!preflight.bypass_risks.is_empty());
    assert_eq!(
        client
            .get_global_transfer_limits()
            .await
            .expect("get limits"),
        GlobalTransferLimits {
            upload_limit_bytes: 0,
            upload_limit_enabled: false,
            download_limit_bytes: 4096,
            download_limit_enabled: true,
        }
    );
    assert_eq!(
        client
            .get_global_transfer_status()
            .await
            .expect("get status"),
        GlobalTransferStatus {
            upload_speed_bps: 111,
            download_speed_bps: 222,
            upload_limit_bytes: 0,
            download_limit_bytes: 4096,
        }
    );

    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 1_000_000,
                enabled: true,
            }),
            Some(DirectionLimitUpdate {
                limit_bytes: 1_048_576,
                enabled: true,
            }),
        )
        .await
        .expect("set limits");
    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 0,
                enabled: false,
            }),
            Some(DirectionLimitUpdate {
                limit_bytes: 0,
                enabled: false,
            }),
        )
        .await
        .expect("set unlimited");

    let requests = server.requests();
    let upload_forms: Vec<HashMap<String, String>> = requests
        .iter()
        .filter(|request| request.path == "/api/v2/transfer/setUploadLimit")
        .map(|request| {
            assert_eq!(request.method, "POST");
            form_map(&request.body)
        })
        .collect();
    let download_forms: Vec<HashMap<String, String>> = requests
        .iter()
        .filter(|request| request.path == "/api/v2/transfer/setDownloadLimit")
        .map(|request| {
            assert_eq!(request.method, "POST");
            form_map(&request.body)
        })
        .collect();
    assert_eq!(upload_forms.len(), 2);
    assert_eq!(download_forms.len(), 2);
    assert_eq!(
        upload_forms[0].get("limit").map(String::as_str),
        Some("1000000")
    );
    assert_eq!(
        download_forms[0].get("limit").map(String::as_str),
        Some("1048576")
    );
    assert_eq!(upload_forms[1].get("limit").map(String::as_str), Some("0"));
    assert_eq!(
        download_forms[1].get("limit").map(String::as_str),
        Some("0")
    );
    assert!(upload_forms.iter().all(|form| !form.contains_key("hashes")));
    assert!(
        requests
            .iter()
            .all(|request| !request.path.contains("toggleSpeedLimitsMode")),
        "no request path may contain toggleSpeedLimitsMode"
    );
    assert!(
        requests.iter().all(|request| {
            request.path != "/api/v2/app/preferences" || request.method == "GET"
        }),
        "preferences must never be written"
    );
}

#[tokio::test]
async fn qb_batch_pause_resume_uses_pipe_hashes_and_v5_fallback() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let hashes = vec![
        HASH_A.to_owned(),
        HASH_B.to_owned(),
        HASH_A.to_owned(),
        HASH_B.to_ascii_uppercase(),
    ];
    client.pause_torrents(&hashes).await.expect("pause batch");
    client.resume_torrents(&hashes).await.expect("resume batch");

    let requests = server.requests();
    let action_paths: Vec<&str> = requests
        .iter()
        .map(|request| request.path.as_str())
        .filter(|path| path.starts_with("/api/v2/torrents/"))
        .collect();
    assert_eq!(
        action_paths,
        vec![
            "/api/v2/torrents/pause",
            "/api/v2/torrents/stop",
            "/api/v2/torrents/resume",
            "/api/v2/torrents/start"
        ]
    );
    let expected = format!("{HASH_A}|{HASH_B}");
    for request in requests
        .iter()
        .filter(|request| request.path.starts_with("/api/v2/torrents/"))
    {
        assert_eq!(request.method, "POST");
        let form = form_map(&request.body);
        assert_eq!(
            form.get("hashes").map(String::as_str),
            Some(expected.as_str())
        );
    }

    // 单 hash 语义保持不变：仍走 /pause 404 → /stop 回退。
    let before_single = server.request_count();
    client.pause(HASH_A).await.expect("single pause");
    let single_paths: Vec<String> = server
        .requests()
        .into_iter()
        .skip(before_single)
        .map(|request| request.path)
        .collect();
    assert_eq!(
        single_paths,
        vec!["/api/v2/torrents/pause", "/api/v2/torrents/stop"]
    );

    // 空列表直接成功且不发请求。
    let before_empty = server.request_count();
    client.pause_torrents(&[]).await.expect("empty pause");
    client.resume_torrents(&[]).await.expect("empty resume");
    assert_eq!(server.request_count(), before_empty);

    // 非法 hash → Config，且不发请求。
    let before_invalid = server.request_count();
    let error = client
        .pause_torrents(&["not-a-hash".to_owned()])
        .await
        .expect_err("invalid hash");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(server.request_count(), before_invalid);

    // 超过 2000 个去重后 hash → Config，且不发请求。
    let too_many: Vec<String> = (0..2001).map(|index| format!("{index:040x}")).collect();
    let before_too_many = server.request_count();
    let error = client
        .resume_torrents(&too_many)
        .await
        .expect_err("too many hashes");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(server.request_count(), before_too_many);
}

struct TrMock {
    session: Value,
    stats: Value,
    torrents: Value,
}

fn tr_handler(config: TrMock) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync {
    move |request| {
        if request.path != "/transmission/rpc" {
            return MockResponse::text(404, "Not Found");
        }
        let session_ok = request
            .headers
            .get("x-transmission-session-id")
            .is_some_and(|value| value == TR_SESSION_ID);
        if !session_ok {
            return MockResponse::text(409, "409: Conflict")
                .header("X-Transmission-Session-Id", TR_SESSION_ID);
        }
        let payload = rpc_payload(request);
        let method = payload["method"].as_str().unwrap_or_default();
        let success = |value: Value| {
            MockResponse::json(200, json!({"result": "success", "arguments": value}))
        };
        match method {
            "session-get" => success(config.session.clone()),
            "session-set" => success(json!({})),
            "session-stats" => success(config.stats.clone()),
            "torrent-get" => success(json!({"torrents": config.torrents.clone()})),
            "torrent-stop" | "torrent-start" => success(json!({})),
            _ => MockResponse::json(
                200,
                json!({"result": "method not allowed", "arguments": {}}),
            ),
        }
    }
}

fn accepted_requests(server: &MockServer) -> Vec<MockRequest> {
    server
        .requests()
        .into_iter()
        .filter(|request| {
            request
                .headers
                .get("x-transmission-session-id")
                .is_some_and(|value| value == TR_SESSION_ID)
        })
        .collect()
}

#[tokio::test]
async fn transmission_preflight_flags_alt_speed_and_session_set_uses_kib_without_alt_key() {
    let server = MockServer::start(tr_handler(TrMock {
        session: json!({
            "version": "4.0.6",
            "speed-limit-up": 512,
            "speed-limit-up-enabled": true,
            "speed-limit-down": 999,
            "speed-limit-down-enabled": false,
            "utp-enabled": true,
            "alt-speed-enabled": true
        }),
        stats: json!({"uploadSpeed": 0, "downloadSpeed": 0}),
        torrents: json!([]),
    }))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());

    let preflight = client.preflight_throttle().await.expect("preflight");
    assert_eq!(
        preflight.bypass_risks,
        vec![TR_ALT_SPEED_ENABLED.to_owned()]
    );
    assert_eq!(preflight.upload_limit_bytes, 512 * 1024);
    assert!(preflight.upload_limit_enabled);
    assert_eq!(preflight.download_limit_bytes, 999 * 1024);
    assert!(!preflight.download_limit_enabled);
    assert_eq!(preflight.utp_rate_limited, Some(true));
    assert_eq!(preflight.tcp_overhead_limited, None);
    assert_eq!(preflight.alt_speed_enabled, Some(true));
    assert!(
        accepted_requests(&server)
            .iter()
            .all(|request| rpc_method(request) == "session-get"),
        "preflight must only read session-get"
    );

    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 1_000_000,
                enabled: true,
            }),
            Some(DirectionLimitUpdate {
                limit_bytes: 1_048_576,
                enabled: true,
            }),
        )
        .await
        .expect("set limits");
    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 1,
                enabled: true,
            }),
            Some(DirectionLimitUpdate {
                limit_bytes: 1025,
                enabled: true,
            }),
        )
        .await
        .expect("set rounded limits");
    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 0,
                enabled: false,
            }),
            Some(DirectionLimitUpdate {
                limit_bytes: 0,
                enabled: false,
            }),
        )
        .await
        .expect("set unlimited");

    let requests = server.requests();
    assert!(
        requests
            .iter()
            .all(|request| !String::from_utf8_lossy(&request.body).contains("alt-speed-enabled")),
        "no RPC request body may contain alt-speed-enabled"
    );
    let set_arguments: Vec<Value> = accepted_requests(&server)
        .iter()
        .filter(|request| rpc_method(request) == "session-set")
        .map(|request| rpc_payload(request)["arguments"].clone())
        .collect();
    assert_eq!(set_arguments.len(), 3);
    assert_eq!(
        set_arguments[0],
        json!({
            "speed-limit-up-enabled": true,
            "speed-limit-up": 977,
            "speed-limit-down-enabled": true,
            "speed-limit-down": 1024
        }),
        "1_000_000 B/s → 977 KB/s (ceil), 1_048_576 B/s → 1024 KB/s"
    );
    assert_eq!(
        set_arguments[1],
        json!({
            "speed-limit-up-enabled": true,
            "speed-limit-up": 1,
            "speed-limit-down-enabled": true,
            "speed-limit-down": 2
        }),
        "sub-KiB non-zero limits round up to at least 1 KB/s"
    );
    assert_eq!(
        set_arguments[2],
        json!({
            "speed-limit-up-enabled": false,
            "speed-limit-up": 0,
            "speed-limit-down-enabled": false,
            "speed-limit-down": 0
        }),
        "0 B/s disables the regular speed limits"
    );
    assert!(
        accepted_requests(&server)
            .iter()
            .all(|request| rpc_method(request) != "session-get"
                || !rpc_payload(request)["arguments"]
                    .as_object()
                    .is_some_and(|arguments| arguments.contains_key("alt-speed-enabled"))),
        "session-get arguments must stay empty"
    );
}

#[tokio::test]
async fn transmission_status_merges_session_stats_speeds_with_regular_limits() {
    let server = MockServer::start(tr_handler(TrMock {
        session: json!({
            "version": "4.0.6",
            "speed-limit-up": 512,
            "speed-limit-up-enabled": true,
            "speed-limit-down": 999,
            "speed-limit-down-enabled": false,
            "utp-enabled": false,
            "alt-speed-enabled": false
        }),
        stats: json!({"uploadSpeed": 12345, "downloadSpeed": 67890}),
        torrents: json!([]),
    }))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    let status = client
        .get_global_transfer_status()
        .await
        .expect("transfer status");
    assert_eq!(
        status,
        GlobalTransferStatus {
            upload_speed_bps: 12345,
            download_speed_bps: 67890,
            upload_limit_bytes: 512 * 1024,
            download_limit_bytes: 999 * 1024,
        }
    );
    let methods: Vec<String> = accepted_requests(&server).iter().map(rpc_method).collect();
    assert_eq!(methods, vec!["session-stats", "session-get"]);
}

#[tokio::test]
async fn transmission_batch_pause_resume_maps_ids_and_skips_missing_hashes() {
    let server = MockServer::start(tr_handler(TrMock {
        session: json!({
            "version": "4.0.6",
            "alt-speed-enabled": false
        }),
        stats: json!({"uploadSpeed": 0, "downloadSpeed": 0}),
        torrents: json!([
            {"id": 7, "hashString": HASH_A},
            {"id": 9, "hashString": HASH_B}
        ]),
    }))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    let requested = vec![
        HASH_B.to_owned(),
        HASH_MISSING.to_ascii_uppercase(),
        HASH_A.to_owned(),
        HASH_B.to_owned(),
    ];
    client
        .pause_torrents(&requested)
        .await
        .expect("pause batch");
    client
        .resume_torrents(&requested)
        .await
        .expect("resume batch");

    let accepted = accepted_requests(&server);
    let methods: Vec<String> = accepted.iter().map(rpc_method).collect();
    assert_eq!(
        methods,
        vec![
            "torrent-get",
            "torrent-stop",
            "torrent-get",
            "torrent-start"
        ]
    );
    for request in accepted
        .iter()
        .filter(|request| rpc_method(request) == "torrent-get")
    {
        assert_eq!(
            rpc_payload(request)["arguments"],
            json!({"fields": ["id", "hashString"]}),
            "batch mapping uses one torrent-get with id/hashString only"
        );
    }
    let stop = accepted
        .iter()
        .find(|request| rpc_method(request) == "torrent-stop")
        .expect("torrent-stop");
    let start = accepted
        .iter()
        .find(|request| rpc_method(request) == "torrent-start")
        .expect("torrent-start");
    assert_eq!(
        rpc_payload(stop)["arguments"],
        json!({"ids": [9, 7]}),
        "missing hash skipped, duplicates removed, input order preserved"
    );
    assert_eq!(rpc_payload(start)["arguments"], json!({"ids": [9, 7]}));

    let before_empty = server.request_count();
    client.pause_torrents(&[]).await.expect("empty pause");
    client.resume_torrents(&[]).await.expect("empty resume");
    assert_eq!(server.request_count(), before_empty);

    // 单 hash 语义保持不变：缺失 hash → NotFound。
    let error = client
        .pause(HASH_MISSING)
        .await
        .expect_err("missing single pause");
    assert!(matches!(error, ClientError::NotFound(_)));
}

#[tokio::test]
async fn qb_preflight_reports_alt_speed_enabled_read_only() {
    let server = MockServer::start(|request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/app/preferences" => MockResponse::json(
            200,
            json!({
                "limit_utp_rate": true,
                "limit_tcp_overhead": true,
                "alternative_speed_limits": true,
                "dl_limit": 0,
                "up_limit": 0
            }),
        ),
        _ => MockResponse::text(404, "Not Found"),
    })
    .await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let preflight = client.preflight_throttle().await.expect("preflight");
    assert_eq!(
        preflight.bypass_risks,
        vec![QB_ALT_SPEED_ENABLED.to_owned()]
    );
    assert_eq!(preflight.alt_speed_enabled, Some(true));
    let requests = server.requests();
    assert_eq!(
        server.paths(),
        vec!["/api/v2/auth/login", "/api/v2/app/preferences"]
    );
    assert!(
        requests
            .iter()
            .all(|request| request.path != "/api/v2/app/preferences"
                || (request.method == "GET" && request.body.is_empty())),
        "preflight must only GET preferences and never write"
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.path.contains("toggleSpeedLimitsMode")),
        "must never toggle alternative speed limits mode"
    );
}

#[tokio::test]
async fn qb_set_limits_only_writes_requested_direction() {
    let server = MockServer::start(qb_handler).await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 123_456,
                enabled: true,
            }),
            None,
        )
        .await
        .expect("upload only");
    client
        .set_global_transfer_limits(
            None,
            Some(DirectionLimitUpdate {
                limit_bytes: 65_536,
                enabled: true,
            }),
        )
        .await
        .expect("download only");
    let paths = server.paths();
    assert!(paths.contains(&"/api/v2/transfer/setUploadLimit".to_owned()));
    assert!(paths.contains(&"/api/v2/transfer/setDownloadLimit".to_owned()));
    let upload_forms: Vec<HashMap<String, String>> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/api/v2/transfer/setUploadLimit")
        .map(|request| form_map(&request.body))
        .collect();
    let download_forms: Vec<HashMap<String, String>> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/api/v2/transfer/setDownloadLimit")
        .map(|request| form_map(&request.body))
        .collect();
    assert_eq!(upload_forms.len(), 1);
    assert_eq!(download_forms.len(), 1);
    assert_eq!(
        upload_forms[0].get("limit").map(String::as_str),
        Some("123456")
    );
    assert_eq!(
        download_forms[0].get("limit").map(String::as_str),
        Some("65536")
    );
}

#[tokio::test]
async fn qb_batch_resume_falls_back_per_hash_and_tolerates_deleted_torrents() {
    let server = MockServer::start(|request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=throttle-sid; HttpOnly; Path=/"),
        "/api/v2/torrents/resume" => {
            let form = form_map(&request.body);
            let hashes = form.get("hashes").map(String::as_str).unwrap_or_default();
            if hashes.contains(HASH_MISSING) {
                MockResponse::text(400, "Bad Request")
            } else {
                MockResponse::text(200, "Ok.")
            }
        }
        _ => MockResponse::text(404, "Not Found"),
    })
    .await;
    let client = driver(DownloaderKind::Qbittorrent, &server.base_url());
    let hashes = vec![
        HASH_A.to_owned(),
        HASH_MISSING.to_owned(),
        "not-a-valid-hash".to_owned(),
        HASH_B.to_owned(),
    ];
    client
        .resume_torrents(&hashes)
        .await
        .expect("batch fallback tolerates missing hash and invalid entries");

    let requests = server.requests();
    let batch = requests
        .iter()
        .find(|request| {
            request.path == "/api/v2/torrents/resume"
                && form_map(&request.body)
                    .get("hashes")
                    .is_some_and(|value| value.contains('|'))
        })
        .expect("batch request");
    let batch_hashes = form_map(&batch.body)
        .get("hashes")
        .cloned()
        .unwrap_or_default();
    assert!(
        !batch_hashes.contains("not-a-valid-hash"),
        "invalid hashes must be filtered before the batch request"
    );
    assert!(batch_hashes.contains(HASH_A));
    assert!(batch_hashes.contains(HASH_MISSING));
    assert!(batch_hashes.contains(HASH_B));

    let single_hashes: Vec<String> = requests
        .iter()
        .filter(|request| {
            request.path == "/api/v2/torrents/resume"
                && form_map(&request.body)
                    .get("hashes")
                    .is_some_and(|value| !value.contains('|'))
        })
        .filter_map(|request| form_map(&request.body).get("hashes").cloned())
        .collect();
    assert!(single_hashes.contains(&HASH_A.to_owned()));
    assert!(single_hashes.contains(&HASH_MISSING.to_owned()));
    assert!(single_hashes.contains(&HASH_B.to_owned()));
}

#[tokio::test]
async fn transmission_preserves_disabled_presets_and_writes_upload_direction_only() {
    let server = MockServer::start(tr_handler(TrMock {
        session: json!({
            "version": "4.0.6",
            "speed-limit-up": 500,
            "speed-limit-up-enabled": false,
            "speed-limit-down": 800,
            "speed-limit-down-enabled": false,
            "utp-enabled": true,
            "alt-speed-enabled": false
        }),
        stats: json!({"uploadSpeed": 0, "downloadSpeed": 0}),
        torrents: json!([]),
    }))
    .await;
    let client = driver(DownloaderKind::Transmission, &server.base_url());
    assert_eq!(
        client
            .get_global_transfer_limits()
            .await
            .expect("get limits"),
        GlobalTransferLimits {
            upload_limit_bytes: 500 * 1024,
            upload_limit_enabled: false,
            download_limit_bytes: 800 * 1024,
            download_limit_enabled: false,
        }
    );
    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 300 * 1024,
                enabled: true,
            }),
            None,
        )
        .await
        .expect("apply upload limit");
    client
        .set_global_transfer_limits(
            Some(DirectionLimitUpdate {
                limit_bytes: 500 * 1024,
                enabled: false,
            }),
            None,
        )
        .await
        .expect("restore disabled preset");

    let set_arguments: Vec<Value> = accepted_requests(&server)
        .iter()
        .filter(|request| rpc_method(request) == "session-set")
        .map(|request| rpc_payload(request)["arguments"].clone())
        .collect();
    assert_eq!(set_arguments.len(), 2);
    assert_eq!(
        set_arguments[0],
        json!({
            "speed-limit-up-enabled": true,
            "speed-limit-up": 300
        }),
        "apply must only write the upload direction"
    );
    assert_eq!(
        set_arguments[1],
        json!({
            "speed-limit-up-enabled": false,
            "speed-limit-up": 500
        }),
        "restore must preserve the disabled preset value"
    );
    assert!(
        accepted_requests(&server)
            .iter()
            .all(|request| !String::from_utf8_lossy(&request.body).contains("alt-speed-enabled")),
        "must never write alt-speed-enabled"
    );
}
