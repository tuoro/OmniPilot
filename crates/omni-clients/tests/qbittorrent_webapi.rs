//! qBittorrent WebAPI old/new response compatibility tests.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use omni_clients::{
    AddTorrentRequest, DownloaderDriver, DownloaderTaskUpdate, HttpClient, TorrentRef,
    TorrentSource, parse_magnet_infohashes_checked, parse_torrent,
};
use omni_storage::{DownloaderKind, DownloaderRecord};
use serde_json::{Value, json};
use support::{MockRequest, MockResponse, MockServer};

const PASSWORD: &str = "secret";
const MAGNET: &str = "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=Magnet";
const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Default)]
struct QbState {
    modern: bool,
    password: String,
    logged_in: bool,
    cookie: String,
    add_requests: Vec<HashMap<String, String>>,
    share_forms: Vec<HashMap<String, String>>,
    torrents: Vec<Value>,
    race_duplicate: bool,
    add_attempted: bool,
    add_status: Option<u16>,
    legacy_cookies: Vec<String>,
}

fn form_map(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn multipart_field_bytes(body: &[u8], name: &str) -> Option<Vec<u8>> {
    let needle = format!("name=\"{name}\"");
    let position = find_subslice(body, needle.as_bytes())?;
    let after = position + needle.len();
    let header_end = find_subslice(&body[after..], b"\r\n\r\n")? + after + 4;
    let rest = &body[header_end..];
    let end = find_subslice(rest, b"\r\n--")?;
    Some(rest[..end].to_vec())
}

fn multipart_field(body: &[u8], name: &str) -> Option<String> {
    String::from_utf8(multipart_field_bytes(body, name)?).ok()
}

fn torrent_bytes(name: &str) -> Vec<u8> {
    let mut info = Vec::new();
    info.extend_from_slice(b"d6:lengthi1024e4:name");
    info.extend_from_slice(format!("{}:", name.len()).as_bytes());
    info.extend_from_slice(name.as_bytes());
    info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
    info.extend_from_slice(&[7_u8; 20]);
    info.push(b'e');
    let mut torrent = Vec::new();
    torrent.extend_from_slice(b"d8:announce23:http://tracker.example/4:info");
    torrent.extend_from_slice(&info);
    torrent.push(b'e');
    torrent
}

fn record(base_url: &str) -> DownloaderRecord {
    DownloaderRecord {
        id: 1,
        name: "mock".to_owned(),
        kind: DownloaderKind::Qbittorrent,
        base_url: base_url.to_owned(),
        username: Some("admin".to_owned()),
        password: Some(PASSWORD.to_owned()),
        default_save_path: None,
        default_category: None,
        default_tags: Vec::new(),
        path_mappings: Vec::new(),
        is_default: false,
        is_active: true,
        timeout_secs: 5,
        created_at: 0,
        updated_at: 0,
    }
}

fn existing_torrent(hash: &str) -> Value {
    json!({
        "hash": hash,
        "name": "Existing",
        "state": "downloading",
        "progress": 0.1,
        "dlspeed": 0,
        "upspeed": 0,
        "eta": 60,
        "size": 1024,
        "total_size": 1024,
        "save_path": "/downloads",
        "category": "",
        "tags": "",
        "ratio": 0.0,
        "num_seeds": 0,
        "num_leechs": 0,
        "added_on": 1,
        "completion_on": 0,
        "dl_limit": -1,
        "up_limit": -1
    })
}

fn metadata_less_torrent(hash: &str) -> Value {
    json!({
        "hash": hash,
        "name": "seed-c",
        "state": "stoppedDL",
        "progress": 0.0,
        "dlspeed": 0,
        "upspeed": 0,
        "eta": 8_640_000,
        "size": 0,
        "total_size": -1,
        "save_path": "/downloads",
        "category": "",
        "tags": "",
        "ratio": 0.0,
        "seeding_time": 0,
        "num_seeds": 0,
        "num_leechs": 0,
        "added_on": 1,
        "completion_on": 0,
        "dl_limit": -1,
        "up_limit": -1,
        "has_metadata": false
    })
}

fn upsert_torrent(torrents: &mut Vec<Value>, hash: &str, name: &str) {
    if let Some(existing) = torrents.iter_mut().find(|item| {
        item["hash"]
            .as_str()
            .is_some_and(|value| value.eq_ignore_ascii_case(hash))
    }) {
        existing["name"] = json!(name);
        return;
    }
    let mut torrent = existing_torrent(hash);
    torrent["name"] = json!(name);
    torrents.push(torrent);
}

fn apply_share_limits(torrents: &mut [Value], form: &HashMap<String, String>, modern: bool) {
    let Some(raw) = form.get("hashes") else {
        return;
    };
    let wanted: Vec<String> = raw
        .split('|')
        .map(|value| value.trim().to_ascii_lowercase())
        .collect();
    for torrent in torrents {
        let Some(hash) = torrent["hash"].as_str() else {
            continue;
        };
        if !wanted.contains(&hash.to_ascii_lowercase()) {
            continue;
        }
        if let Some(value) = form
            .get("ratioLimit")
            .and_then(|value| value.parse::<f64>().ok())
        {
            torrent["ratio_limit"] = json!(value);
        }
        if let Some(value) = form
            .get("seedingTimeLimit")
            .and_then(|value| value.parse::<i64>().ok())
        {
            torrent["seeding_time_limit"] = json!(value);
        }
        if let Some(value) = form
            .get("inactiveSeedingTimeLimit")
            .and_then(|value| value.parse::<i64>().ok())
        {
            torrent["inactive_seeding_time_limit"] = json!(value);
        }
        if modern {
            if let Some(value) = form.get("shareLimitAction") {
                torrent["share_limit_action"] = json!(value);
            }
            if let Some(value) = form.get("shareLimitsMode") {
                torrent["share_limits_mode"] = json!(value);
            }
        }
    }
}

fn qb_handler(state: Arc<Mutex<QbState>>) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync {
    move |request| {
        let mut state = state.lock().expect("qb lock");
        if request.path == "/api/v2/auth/login" {
            let form = form_map(&request.body);
            let ok = form.get("username").map(String::as_str) == Some("admin")
                && form.get("password").map(String::as_str) == Some(state.password.as_str());
            if !ok {
                return if state.modern {
                    MockResponse::text(401, "Unauthorized")
                } else {
                    MockResponse::text(200, "Fails.")
                };
            }
            state.logged_in = true;
            if state.cookie.is_empty() {
                state.cookie = if state.modern {
                    "QBT_SID_8080=sid-new".to_owned()
                } else {
                    "SID=sid-old".to_owned()
                };
            }
            if state.modern && state.legacy_cookies.is_empty() {
                // 反向代理可能附带自己的 `SID`，不能当成 qBittorrent 的会话。
                return MockResponse::new(204)
                    .header("Set-Cookie", "SID=proxy; Path=/")
                    .header("Set-Cookie", &format!("{}; HttpOnly; Path=/", state.cookie));
            }
            let cookies = if state.legacy_cookies.is_empty() {
                vec![state.cookie.clone()]
            } else {
                state.legacy_cookies.clone()
            };
            let mut response = if state.modern {
                MockResponse::new(204)
            } else {
                MockResponse::text(200, "Ok.")
            };
            for cookie in cookies {
                response = response.header("Set-Cookie", &format!("{cookie}; HttpOnly; Path=/"));
            }
            return response;
        }
        let expected_cookie = state.cookie.as_str();
        let cookie_ok = request.headers.get("cookie").is_some_and(|header| {
            header
                .split("; ")
                .any(|pair| pair.trim() == expected_cookie)
        });
        if !cookie_ok {
            return MockResponse::text(403, "Forbidden");
        }
        match request.path.as_str() {
            "/api/v2/app/version" => {
                MockResponse::text(200, if state.modern { "v5.3.2" } else { "v4.6.7" })
            }
            "/api/v2/torrents/add" => {
                let content_type = request
                    .headers
                    .get("content-type")
                    .cloned()
                    .unwrap_or_default();
                let multipart = content_type.starts_with("multipart/form-data");
                let fields = if multipart {
                    ["paused", "stopped", "savepath", "category", "tags"]
                        .into_iter()
                        .filter_map(|name| {
                            multipart_field(&request.body, name)
                                .map(|value| (name.to_owned(), value))
                        })
                        .collect::<HashMap<_, _>>()
                } else {
                    form_map(&request.body)
                };
                let added = if multipart {
                    multipart_field_bytes(&request.body, "torrents")
                        .and_then(|bytes| parse_torrent(&bytes).ok())
                        .map(|meta| (meta.info_hash, meta.name))
                } else {
                    fields
                        .get("urls")
                        .and_then(|url| parse_magnet_infohashes_checked(url).ok())
                        .and_then(|hashes| hashes.into_iter().next())
                        .map(|hash| (hash, "Magnet".to_owned()))
                };
                state.add_requests.push(fields);
                state.add_attempted = true;
                if let Some(status) = state.add_status {
                    return MockResponse::text(status, "bad torrent");
                }
                if state.race_duplicate {
                    return if state.modern {
                        MockResponse::json(409, json!({"error": "Conflict"}))
                    } else {
                        MockResponse::text(200, "Fails.")
                    };
                }
                let added_hash = if let Some((hash, name)) = added {
                    upsert_torrent(&mut state.torrents, &hash, &name);
                    hash
                } else {
                    HASH.to_owned()
                };
                if state.modern {
                    let status = if multipart { 200 } else { 202 };
                    MockResponse::json(
                        status,
                        json!({
                            "added_torrent_ids": [added_hash],
                            "failure_count": 0,
                            "pending_count": if status == 202 { 1 } else { 0 },
                            "success_count": if status == 202 { 0 } else { 1 }
                        }),
                    )
                } else {
                    MockResponse::text(200, "Ok.")
                }
            }
            "/api/v2/torrents/info" => {
                if !state.add_attempted {
                    return MockResponse::json(200, json!([]));
                }
                let Some(raw) = request.query_param("hashes") else {
                    return MockResponse::json(200, json!(state.torrents.clone()));
                };
                let wanted: Vec<String> = raw
                    .split('|')
                    .map(|value| value.trim().to_ascii_lowercase())
                    .collect();
                let items: Vec<Value> = state
                    .torrents
                    .iter()
                    .filter(|item| {
                        let hash = item["hash"].as_str().unwrap_or("").to_ascii_lowercase();
                        let v1 = item["infohash_v1"]
                            .as_str()
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let v2 = item["infohash_v2"]
                            .as_str()
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        wanted.iter().any(|candidate| {
                            candidate == &hash
                                || candidate == &v1
                                || candidate == &v2
                                || (candidate.len() == 40
                                    && ((v2.len() == 64 && v2.starts_with(candidate))
                                        || (hash.len() == 64 && hash.starts_with(candidate))))
                        })
                    })
                    .cloned()
                    .collect();
                MockResponse::json(200, json!(items))
            }
            "/api/v2/torrents/files" => MockResponse::json(200, json!([])),
            "/api/v2/torrents/setShareLimits" => {
                let form = form_map(&request.body);
                let required: &[&str] = if state.modern {
                    &[
                        "hashes",
                        "ratioLimit",
                        "seedingTimeLimit",
                        "inactiveSeedingTimeLimit",
                        "shareLimitAction",
                        "shareLimitsMode",
                    ]
                } else {
                    &[
                        "hashes",
                        "ratioLimit",
                        "seedingTimeLimit",
                        "inactiveSeedingTimeLimit",
                    ]
                };
                let missing: Vec<&str> = required
                    .iter()
                    .copied()
                    .filter(|key| !form.contains_key(*key))
                    .collect();
                if !missing.is_empty() {
                    return MockResponse::text(
                        400,
                        &format!("Missing required parameters: {}", missing.join(", ")),
                    );
                }
                state.share_forms.push(form.clone());
                let modern = state.modern;
                apply_share_limits(&mut state.torrents, &form, modern);
                MockResponse::text(200, "")
            }
            _ => MockResponse::text(404, "Not Found"),
        }
    }
}

async fn setup(modern: bool) -> (MockServer, Arc<Mutex<QbState>>, DownloaderDriver) {
    let state = Arc::new(Mutex::new(QbState {
        modern,
        password: PASSWORD.to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let driver =
        DownloaderDriver::from_record(http, &record(&server.base_url())).expect("driver builds");
    (server, state, driver)
}

#[tokio::test]
async fn qb_login_supports_old_and_new_webapi_success_and_failure() {
    for modern in [false, true] {
        let (_server, state, client) = setup(modern).await;
        let version = client
            .test_connection()
            .await
            .unwrap_or_else(|error| panic!("modern={modern}: login must succeed: {error:?}"));
        assert_eq!(version, if modern { "v5.3.2" } else { "v4.6.7" });

        state.lock().expect("lock").password = "wrong".to_owned();
        let http = HttpClient::new(8, 4).expect("http client");
        let wrong = DownloaderDriver::from_record(http, &record(&_server.base_url()))
            .expect("driver builds");
        let error = wrong
            .test_connection()
            .await
            .expect_err("wrong password must fail");
        assert!(
            matches!(error, omni_clients::ClientError::AuthRejected(_)),
            "modern={modern}: wrong password error: {error:?}"
        );
        assert!(
            error.to_string().contains("login rejected"),
            "modern={modern}: error must say login rejected: {error}"
        );
    }
}

#[tokio::test]
async fn qb_legacy_login_later_duplicate_sid_overrides_earlier() {
    let (_server, state, client) = setup(false).await;
    {
        let mut guard = state.lock().expect("lock");
        guard.cookie = "SID=proxy".to_owned();
        guard.legacy_cookies = vec!["SID=sid-old".to_owned(), "SID=proxy".to_owned()];
    }
    let version = client
        .test_connection()
        .await
        .expect("a later duplicate cookie name must override the earlier value");
    assert_eq!(version, "v4.6.7");
}

#[tokio::test]
async fn qb_modern_cookie_requires_official_prefix() {
    let (_server, state, client) = setup(true).await;
    {
        let mut guard = state.lock().expect("lock");
        guard.cookie = "SID=sid-fallback".to_owned();
        guard.legacy_cookies = vec![
            "QBT_SIDPROXY=proxy".to_owned(),
            "SID=sid-fallback".to_owned(),
        ];
    }
    let version = client
        .test_connection()
        .await
        .expect("a cookie that merely starts with QBT_SID must not shadow the session");
    assert_eq!(version, "v5.3.2");
}

#[tokio::test]
async fn qb_add_sends_paused_and_stopped_for_magnet_and_file() {
    for modern in [false, true] {
        let (_server, state, client) = setup(modern).await;
        for paused in [false, true] {
            let request = AddTorrentRequest {
                source: Some(TorrentSource::Link(MAGNET.to_owned())),
                paused,
                ..AddTorrentRequest::default()
            };
            let outcome = client
                .add_torrent(&request)
                .await
                .unwrap_or_else(|error| panic!("modern={modern} paused={paused}: add: {error:?}"));
            assert!(!outcome.duplicate);
            assert_eq!(
                outcome.name.as_deref(),
                Some("Magnet"),
                "modern={modern} paused={paused}: magnet add must resolve the parsed torrent name"
            );
            let torrents = state.lock().expect("lock").torrents.clone();
            assert_eq!(torrents.len(), 1, "modern={modern} paused={paused}");
            assert_eq!(torrents[0]["hash"], json!(HASH));
            assert_eq!(torrents[0]["name"], json!("Magnet"));
            state.lock().expect("lock").torrents.clear();
        }
        let file_bytes = torrent_bytes("Movie");
        let file_hash = parse_torrent(&file_bytes).expect("valid torrent").info_hash;
        let file = AddTorrentRequest {
            source: Some(TorrentSource::Torrent {
                bytes: file_bytes,
                filename: "Movie.torrent".to_owned(),
            }),
            paused: true,
            ..AddTorrentRequest::default()
        };
        let outcome = client
            .add_torrent(&file)
            .await
            .unwrap_or_else(|error| panic!("modern={modern} file add: {error:?}"));
        assert!(!outcome.duplicate);
        assert_eq!(
            outcome.info_hash.as_deref(),
            Some(file_hash.as_str()),
            "modern={modern}: file add must resolve the parsed torrent hash"
        );
        assert_eq!(
            outcome.name.as_deref(),
            Some("Movie"),
            "modern={modern}: file add must resolve the parsed torrent name"
        );
        let torrents = state.lock().expect("lock").torrents.clone();
        assert_eq!(torrents.len(), 1, "modern={modern}");
        assert_eq!(
            torrents[0]["hash"],
            json!(file_hash),
            "modern={modern}: fake qBittorrent must register the real file hash, not the magnet hash"
        );
        assert_eq!(torrents[0]["name"], json!("Movie"), "modern={modern}");
        let requests = &state.lock().expect("lock").add_requests;
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].get("paused").map(String::as_str), Some("false"));
        assert_eq!(
            requests[0].get("stopped").map(String::as_str),
            Some("false")
        );
        assert_eq!(requests[1].get("paused").map(String::as_str), Some("true"));
        assert_eq!(requests[1].get("stopped").map(String::as_str), Some("true"));
        assert_eq!(requests[2].get("paused").map(String::as_str), Some("true"));
        assert_eq!(requests[2].get("stopped").map(String::as_str), Some("true"));
    }
}

#[tokio::test]
async fn qb_share_limits_preserve_unset_current_values_and_default_only_legacy() {
    for modern in [false, true] {
        let (_server, state, client) = setup(modern).await;
        let mut torrent = existing_torrent(HASH);
        torrent["ratio_limit"] = json!(1.5);
        torrent["seeding_time_limit"] = json!(120);
        torrent["inactive_seeding_time_limit"] = json!(240);
        if modern {
            torrent["share_limit_action"] = json!("Stop");
            torrent["share_limits_mode"] = json!("MatchAll");
        }
        {
            let mut guard = state.lock().expect("lock");
            guard.torrents.push(torrent);
            guard.add_attempted = true;
        }
        let update = DownloaderTaskUpdate {
            ratio_limit: Some(2.0),
            ..DownloaderTaskUpdate::default()
        };
        client
            .update(&TorrentRef::new(HASH, None), &update)
            .await
            .unwrap_or_else(|error| panic!("modern={modern}: setShareLimits: {error:?}"));
        let forms = state.lock().expect("lock").share_forms.clone();
        assert_eq!(forms.len(), 1);
        assert_eq!(
            forms[0].get("ratioLimit").map(String::as_str),
            Some("2"),
            "modern={modern}"
        );
        assert_eq!(
            forms[0].get("seedingTimeLimit").map(String::as_str),
            Some("120"),
            "unset seeding time must keep current value"
        );
        assert_eq!(
            forms[0].get("inactiveSeedingTimeLimit").map(String::as_str),
            Some("240")
        );
        if modern {
            assert_eq!(
                forms[0].get("shareLimitAction").map(String::as_str),
                Some("Stop")
            );
            assert_eq!(
                forms[0].get("shareLimitsMode").map(String::as_str),
                Some("MatchAll")
            );
        } else {
            assert_eq!(
                forms[0].get("shareLimitAction").map(String::as_str),
                Some("Default")
            );
            assert_eq!(
                forms[0].get("shareLimitsMode").map(String::as_str),
                Some("Default")
            );
        }
        let torrents = state.lock().expect("lock").torrents.clone();
        assert_eq!(
            torrents[0]["ratio_limit"],
            json!(2.0),
            "modern={modern}: setShareLimits must update the torrent state"
        );
        assert_eq!(torrents[0]["seeding_time_limit"], json!(120));
        assert_eq!(torrents[0]["inactive_seeding_time_limit"], json!(240));
        if modern {
            assert_eq!(torrents[0]["share_limit_action"], json!("Stop"));
            assert_eq!(torrents[0]["share_limits_mode"], json!("MatchAll"));
        } else {
            assert!(
                torrents[0].get("share_limit_action").is_none(),
                "4.6.7 torrents have no share_limit_action"
            );
            assert!(
                torrents[0].get("share_limits_mode").is_none(),
                "4.6.7 torrents have no share_limits_mode"
            );
        }

        state.lock().expect("lock").share_forms.clear();
        let update = DownloaderTaskUpdate {
            seeding_time_limit: Some(300),
            ..DownloaderTaskUpdate::default()
        };
        client
            .update(&TorrentRef::new(HASH, None), &update)
            .await
            .unwrap_or_else(|error| panic!("modern={modern}: setShareLimits: {error:?}"));
        let forms = state.lock().expect("lock").share_forms.clone();
        assert_eq!(forms.len(), 1);
        assert_eq!(
            forms[0].get("seedingTimeLimit").map(String::as_str),
            Some("300")
        );
        assert_eq!(
            forms[0].get("ratioLimit").map(String::as_str),
            Some("2"),
            "second update must keep the ratio written by the first update"
        );
        let torrents = state.lock().expect("lock").torrents.clone();
        assert_eq!(
            torrents[0]["ratio_limit"],
            json!(2.0),
            "modern={modern}: ratio written by the first update must survive"
        );
        assert_eq!(torrents[0]["seeding_time_limit"], json!(300));
        assert_eq!(torrents[0]["inactive_seeding_time_limit"], json!(240));
    }
}

#[tokio::test]
async fn qb_duplicate_add_409_and_legacy_fails_return_duplicate_for_magnet_and_file() {
    for modern in [false, true] {
        let file_bytes = torrent_bytes("Movie");
        let file_hash = parse_torrent(&file_bytes).expect("valid torrent").info_hash;
        for (source, hash) in [
            (TorrentSource::Link(MAGNET.to_owned()), HASH.to_owned()),
            (
                TorrentSource::Torrent {
                    bytes: file_bytes,
                    filename: "Movie.torrent".to_owned(),
                },
                file_hash,
            ),
        ] {
            let (_server, state, client) = setup(modern).await;
            {
                let mut locked = state.lock().expect("lock");
                locked.torrents.push(existing_torrent(&hash));
                locked.race_duplicate = true;
            }
            let request = AddTorrentRequest {
                source: Some(source),
                ..AddTorrentRequest::default()
            };
            let outcome = client.add_torrent(&request).await.unwrap_or_else(|error| {
                panic!("modern={modern}: duplicate add must succeed: {error:?}")
            });
            assert!(outcome.duplicate, "modern={modern}");
            assert_eq!(outcome.info_hash.as_deref(), Some(hash.as_str()));
        }
    }
}

#[tokio::test]
async fn qb_other_add_failures_still_error_in_both_modes() {
    for modern in [false, true] {
        let (_server, state, client) = setup(modern).await;
        state.lock().expect("lock").add_status = Some(415);
        let request = AddTorrentRequest {
            source: Some(TorrentSource::Link(MAGNET.to_owned())),
            ..AddTorrentRequest::default()
        };
        let error = client
            .add_torrent(&request)
            .await
            .expect_err("415 must error");
        assert!(
            matches!(error, omni_clients::ClientError::Status { status: 415, .. }),
            "modern={modern}: unexpected error: {error:?}"
        );
    }
}

#[tokio::test]
async fn qb_metadata_less_magnet_lists_with_zero_size_and_keeps_other_torrents() {
    const MAGNET_HASH: &str = "fedcba9876543210fedcba9876543210fedcba98";
    for modern in [false, true] {
        let (_server, state, client) = setup(modern).await;
        {
            let mut guard = state.lock().expect("lock");
            guard.torrents.push(existing_torrent(HASH));
            guard.torrents.push(metadata_less_torrent(MAGNET_HASH));
            guard.add_attempted = true;
        }
        let torrents = client.list_torrents().await.unwrap_or_else(|error| {
            panic!("modern={modern}: metadata-less magnet must not break list: {error:?}")
        });
        assert_eq!(torrents.len(), 2, "modern={modern}");
        let magnet = torrents
            .iter()
            .find(|item| item.info_hash == MAGNET_HASH)
            .expect("metadata-less magnet listed");
        assert_eq!(magnet.size_bytes, 0, "modern={modern}");
        assert_eq!(magnet.downloaded_bytes, 0, "modern={modern}");
        assert_eq!(magnet.progress, 0.0, "modern={modern}");
        assert_eq!(
            magnet.status,
            omni_storage::DownloadStatus::Paused,
            "modern={modern}"
        );
        assert_eq!(magnet.eta, None, "modern={modern}");
        let other = torrents
            .iter()
            .find(|item| item.info_hash == HASH)
            .expect("other torrent listed");
        assert_eq!(other.size_bytes, 1024, "modern={modern}");
        assert_eq!(other.downloaded_bytes, 102, "modern={modern}");
        assert_eq!(
            other.status,
            omni_storage::DownloadStatus::Downloading,
            "modern={modern}"
        );

        let details = client.list_torrent_details().await.unwrap_or_else(|error| {
            panic!("modern={modern}: metadata-less magnet must not break details: {error:?}")
        });
        let magnet = details
            .iter()
            .find(|item| item.hash == MAGNET_HASH)
            .expect("metadata-less magnet detail");
        assert_eq!(magnet.total_size_bytes, 0, "modern={modern}");
        assert_eq!(magnet.progress, 0.0, "modern={modern}");
        assert!(!magnet.is_complete, "modern={modern}");
        assert!(!magnet.is_seeding, "modern={modern}");
        assert!(
            magnet.is_downloading,
            "modern={modern}: stoppedDL is still an unfinished download"
        );
        assert!(magnet.files.is_empty(), "modern={modern}");
        let other = details
            .iter()
            .find(|item| item.hash == HASH)
            .expect("other torrent detail");
        assert_eq!(other.total_size_bytes, 1024, "modern={modern}");
        assert!(!other.is_complete, "modern={modern}");
    }
}
