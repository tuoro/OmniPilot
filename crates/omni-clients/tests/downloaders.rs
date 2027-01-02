//! Mock qBittorrent WebUI v2 / Transmission JSON-RPC 全链路测试。

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use omni_clients::{
    AddTorrentRequest, ClientError, DownloaderDriver, DownloaderTaskUpdate, HttpClient,
    MAX_RESPONSE_BYTES, MAX_TORRENT_INFO_RESPONSE_BYTES, MAX_TORRENT_LIST_RESPONSE_BYTES,
    TorrentRef, TorrentSource, TransmissionClient, parse_magnet_infohash, parse_magnet_infohashes,
    parse_torrent,
};
use omni_storage::{DownloaderKind, DownloaderRecord};
use serde_json::{Value, json};
use support::{MockRequest, MockResponse, MockServer};

const QB_PASSWORD: &str = "S3cret-QB-Passw0rd!";
const TR_PASSWORD: &str = "S3cret-TR-Passw0rd!";
const MAGNET_A: &str =
    "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=Magnet%20Title";
const MAGNET_A_HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn tref(hash: &str) -> TorrentRef {
    TorrentRef::new(hash, None)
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

fn record(kind: DownloaderKind, base_url: &str, password: &str) -> DownloaderRecord {
    record_with_id(1, kind, base_url, password)
}

fn record_with_id(
    id: i64,
    kind: DownloaderKind,
    base_url: &str,
    password: &str,
) -> DownloaderRecord {
    DownloaderRecord {
        id,
        name: "mock".to_owned(),
        kind,
        base_url: base_url.to_owned(),
        username: Some("admin".to_owned()),
        password: Some(password.to_owned()),
        default_save_path: Some("/downloads".to_owned()),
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

fn form_map(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

fn hybrid_torrent_bytes(name: &str) -> Vec<u8> {
    let mut info = b"d9:file treed".to_vec();
    info.extend_from_slice(format!("{}:", name.len()).as_bytes());
    info.extend_from_slice(name.as_bytes());
    info.extend_from_slice(b"d0:d6:lengthi1024e11:pieces root32:");
    info.extend_from_slice(&[0x22_u8; 32]);
    info.extend_from_slice(b"eee6:lengthi1024e12:meta versioni2e4:name");
    info.extend_from_slice(format!("{}:", name.len()).as_bytes());
    info.extend_from_slice(name.as_bytes());
    info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:0123456789abcdefghije");
    let mut out = b"d4:info".to_vec();
    out.extend_from_slice(&info);
    out.push(b'e');
    out
}

fn v2_only_torrent_bytes(name: &str) -> Vec<u8> {
    let mut info = b"d9:file treed".to_vec();
    info.extend_from_slice(format!("{}:", name.len()).as_bytes());
    info.extend_from_slice(name.as_bytes());
    info.extend_from_slice(b"d0:d6:lengthi1024e11:pieces root32:");
    info.extend_from_slice(&[0x33_u8; 32]);
    info.extend_from_slice(b"eee12:meta versioni2e4:name");
    info.extend_from_slice(format!("{}:", name.len()).as_bytes());
    info.extend_from_slice(name.as_bytes());
    info.extend_from_slice(b"12:piece lengthi16384ee");
    let mut out = b"d4:info".to_vec();
    out.extend_from_slice(&info);
    out.push(b'e');
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn multipart_field(body: &[u8], name: &str) -> Option<Vec<u8>> {
    let needle = format!("name=\"{name}\"");
    let position = find_subslice(body, needle.as_bytes())?;
    let after = position + needle.len();
    let header_end = find_subslice(&body[after..], b"\r\n\r\n")? + after + 4;
    let rest = &body[header_end..];
    let end = find_subslice(rest, b"\r\n--")?;
    Some(rest[..end].to_vec())
}

#[derive(Default)]
struct QbState {
    password: String,
    sid: String,
    login_count: usize,
    always_403: bool,
    rotate_once: bool,
    always_ok_add: bool,
    truncate_v2_hash: bool,
    fail_info_after_add: bool,
    v5: bool,
    torrents: Vec<Value>,
    last_delete_files: Option<String>,
}

fn qb_torrent(hash: &str, name: &str, save_path: &str, category: &str, tags: &str) -> Value {
    json!({
        "hash": hash,
        "name": name,
        "state": "downloading",
        "progress": 0.25,
        "dlspeed": 1000,
        "upspeed": 200,
        "eta": 60,
        "size": 1000,
        "total_size": 2000,
        "save_path": save_path,
        "category": category,
        "tags": tags,
        "ratio": 0.5,
        "num_seeds": 2,
        "num_leechs": 3,
        "added_on": 1_700_000_000,
        "completion_on": 0,
        "dl_limit": -1,
        "up_limit": -1
    })
}

fn qb_handler(state: Arc<Mutex<QbState>>) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync {
    move |request| {
        let mut state = state.lock().expect("qb state lock");
        if request.path == "/api/v2/auth/login" {
            let form = form_map(&request.body);
            let ok = form.get("username").map(String::as_str) == Some("admin")
                && form.get("password").map(String::as_str) == Some(state.password.as_str());
            if !ok {
                return MockResponse::text(403, "Fails.");
            }
            state.login_count += 1;
            let cookie = if state.rotate_once && state.login_count == 1 {
                state.sid = "sid-2".to_owned();
                "sid-1".to_owned()
            } else {
                state.sid.clone()
            };
            return MockResponse::text(200, "Ok.")
                .header("Set-Cookie", &format!("SID={cookie}; HttpOnly; Path=/"));
        }
        let expected_cookie = format!("SID={}", state.sid);
        let authorized = request
            .headers
            .get("cookie")
            .is_some_and(|value| value == &expected_cookie);
        if !authorized_ok(authorized, state.always_403) {
            return MockResponse::text(403, "Forbidden");
        }
        match request.path.as_str() {
            "/api/v2/app/version" => MockResponse::text(200, "v4.6.0"),
            "/api/v2/torrents/add" => {
                let content_type = request
                    .headers
                    .get("content-type")
                    .cloned()
                    .unwrap_or_default();
                let (mut hash, name, save_path, category, tags) =
                    if content_type.starts_with("multipart/form-data") {
                        let file = multipart_field(&request.body, "torrents")
                            .expect("multipart torrent part");
                        let meta = parse_torrent(&file).expect("valid torrent bytes");
                        let save = multipart_field(&request.body, "savepath")
                            .map(|v| String::from_utf8_lossy(&v).into_owned())
                            .unwrap_or_default();
                        let category = multipart_field(&request.body, "category")
                            .map(|v| String::from_utf8_lossy(&v).into_owned())
                            .unwrap_or_default();
                        let tags = multipart_field(&request.body, "tags")
                            .map(|v| String::from_utf8_lossy(&v).into_owned())
                            .unwrap_or_default();
                        (meta.info_hash, meta.name, save, category, tags)
                    } else {
                        let form = form_map(&request.body);
                        let link = form.get("urls").cloned().unwrap_or_default();
                        let hash = parse_magnet_infohashes(&link).pop().expect("magnet hash");
                        (
                            hash,
                            "Magnet Title".to_owned(),
                            form.get("savepath").cloned().unwrap_or_default(),
                            form.get("category").cloned().unwrap_or_default(),
                            form.get("tags").cloned().unwrap_or_default(),
                        )
                    };
                let mut stored_v2 = None;
                if state.truncate_v2_hash && hash.len() == 64 {
                    stored_v2 = Some(hash.clone());
                    hash = hash[..40].to_owned();
                }
                if state.torrents.iter().any(|item| {
                    ["hash", "infohash_v1", "infohash_v2"].iter().any(|field| {
                        item[*field].as_str().is_some_and(|existing| {
                            !existing.is_empty() && test_hash_matches(&hash, existing)
                        })
                    })
                }) {
                    if state.always_ok_add {
                        return MockResponse::text(200, "Ok.");
                    }
                    return MockResponse::text(200, "Fails.");
                }
                let mut stored = qb_torrent(&hash, &name, &save_path, &category, &tags);
                if let Some(v2) = stored_v2 {
                    stored["infohash_v2"] = json!(v2);
                }
                state.torrents.push(stored);
                MockResponse::text(200, "Ok.")
            }
            "/api/v2/torrents/info" => {
                if state.fail_info_after_add && !state.torrents.is_empty() {
                    return MockResponse::text(500, "list failure");
                }
                let torrents = match request.query_param("hashes") {
                    Some(raw) => state
                        .torrents
                        .iter()
                        .filter(|item| qb_value_matches_hashes(item, &raw))
                        .cloned()
                        .collect(),
                    None => state.torrents.clone(),
                };
                MockResponse::json(200, Value::Array(torrents))
            }
            "/api/v2/torrents/pause" | "/api/v2/torrents/stop" => {
                let v5_path = request.path.ends_with("/stop");
                if v5_path != state.v5 {
                    return MockResponse::text(404, "Not Found");
                }
                let form = form_map(&request.body);
                let hashes = form.get("hashes").cloned().unwrap_or_default();
                for item in &mut state.torrents {
                    if qb_value_matches_hashes(item, &hashes) {
                        item["state"] = json!("pausedDL");
                    }
                }
                MockResponse::text(200, "")
            }
            "/api/v2/torrents/resume" | "/api/v2/torrents/start" => {
                let v5_path = request.path.ends_with("/start");
                if v5_path != state.v5 {
                    return MockResponse::text(404, "Not Found");
                }
                let form = form_map(&request.body);
                let hashes = form.get("hashes").cloned().unwrap_or_default();
                for item in &mut state.torrents {
                    if qb_value_matches_hashes(item, &hashes) {
                        item["state"] = json!("downloading");
                    }
                }
                MockResponse::text(200, "")
            }
            "/api/v2/torrents/delete" => {
                let form = form_map(&request.body);
                let hashes = form.get("hashes").cloned().unwrap_or_default();
                state.last_delete_files = form.get("deleteFiles").cloned();
                state
                    .torrents
                    .retain(|item| !qb_value_matches_hashes(item, &hashes));
                MockResponse::text(200, "")
            }
            "/api/v2/torrents/setDownloadLimit"
            | "/api/v2/torrents/setUploadLimit"
            | "/api/v2/torrents/setCategory"
            | "/api/v2/torrents/addTags"
            | "/api/v2/torrents/removeTags"
            | "/api/v2/torrents/setLocation"
            | "/api/v2/torrents/setShareLimits" => {
                let form = form_map(&request.body);
                let hashes = form.get("hashes").cloned().unwrap_or_default();
                for item in &mut state.torrents {
                    if !qb_value_matches_hashes(item, &hashes) {
                        continue;
                    }
                    match request.path.as_str() {
                        "/api/v2/torrents/setDownloadLimit" => {
                            item["dl_limit"] = json!(
                                form.get("limit")
                                    .and_then(|value| value.parse::<i64>().ok())
                                    .unwrap_or(-1)
                            );
                        }
                        "/api/v2/torrents/setUploadLimit" => {
                            item["up_limit"] = json!(
                                form.get("limit")
                                    .and_then(|value| value.parse::<i64>().ok())
                                    .unwrap_or(-1)
                            );
                        }
                        "/api/v2/torrents/setCategory" => {
                            item["category"] =
                                json!(form.get("category").cloned().unwrap_or_default());
                        }
                        "/api/v2/torrents/addTags" => {
                            let new_tags = form.get("tags").cloned().unwrap_or_default();
                            let existing = item["tags"].as_str().unwrap_or("").to_owned();
                            let combined = if existing.is_empty() {
                                new_tags
                            } else {
                                format!("{existing},{new_tags}")
                            };
                            item["tags"] = json!(combined);
                        }
                        "/api/v2/torrents/removeTags" => {
                            let removed: Vec<String> = form
                                .get("tags")
                                .cloned()
                                .unwrap_or_default()
                                .split(',')
                                .map(|tag| tag.trim().to_owned())
                                .filter(|tag| !tag.is_empty())
                                .collect();
                            let kept: Vec<&str> = item["tags"]
                                .as_str()
                                .unwrap_or("")
                                .split(',')
                                .map(str::trim)
                                .filter(|tag| !tag.is_empty() && !removed.iter().any(|r| r == tag))
                                .collect();
                            item["tags"] = json!(kept.join(","));
                        }
                        "/api/v2/torrents/setLocation" => {
                            item["save_path"] =
                                json!(form.get("location").cloned().unwrap_or_default());
                        }
                        "/api/v2/torrents/setShareLimits" => {
                            item["ratio"] = json!(
                                form.get("ratioLimit")
                                    .and_then(|value| value.parse::<f64>().ok())
                                    .unwrap_or(0.5)
                            );
                        }
                        _ => {}
                    }
                }
                MockResponse::text(200, "")
            }
            _ => MockResponse::text(404, "Not Found"),
        }
    }
}

fn qb_value_matches_hashes(item: &Value, raw: &str) -> bool {
    // 忠实模拟真实 qBittorrent `TorrentFilter::matchHash`：仅按当前 TorrentID（`hash`）匹配，
    // 不匹配 `infohash_v1`/`infohash_v2`；仅当测试未启用截断（64 位 `hash`）时允许 40 位前缀匹配。
    let wanted: Vec<String> = raw
        .split('|')
        .map(|hash| hash.trim().to_ascii_lowercase())
        .filter(|hash| !hash.is_empty())
        .collect();
    let hash = item["hash"].as_str().unwrap_or("").to_ascii_lowercase();
    wanted.iter().any(|candidate| {
        candidate == &hash
            || (candidate.len() == 40 && hash.len() == 64 && hash.starts_with(candidate))
    })
}

fn test_hash_matches(left: &str, right: &str) -> bool {
    let left = left.to_ascii_lowercase();
    let right = right.to_ascii_lowercase();
    left == right
        || (left.len() == 64 && right.len() == 40 && left.starts_with(&right))
        || (right.len() == 64 && left.len() == 40 && right.starts_with(&left))
}

fn authorized_ok(authorized: bool, always_403: bool) -> bool {
    authorized && !always_403
}

#[tokio::test]
async fn qbittorrent_full_flow_session_cache_duplicate_and_redaction() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = omni_clients::DownloaderDriver::from_record(
        http.clone(),
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver builds");
    assert_eq!(client.test_connection().await.expect("version"), "v4.6.0");

    let magnet = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        save_path: Some("/downloads/private".to_owned()),
        category: Some("tv".to_owned()),
        tags: vec!["pt".to_owned(), "hd".to_owned()],
        paused: false,
        ratio_limit: Some(1.5),
        seeding_time_limit: Some(60),
        download_limit: Some(1024),
        upload_limit: Some(512),
    };
    let outcome = client.add_torrent(&magnet).await.expect("magnet add");
    assert!(!outcome.duplicate);
    assert_eq!(
        outcome.info_hash.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );

    let bytes = torrent_bytes("Test.Movie.2024");
    let meta = parse_torrent(&bytes).expect("parse torrent");
    let file_request = AddTorrentRequest {
        source: Some(TorrentSource::Torrent {
            bytes: bytes.clone(),
            filename: "test.torrent".to_owned(),
        }),
        save_path: Some("/downloads".to_owned()),
        category: Some("movie".to_owned()),
        tags: vec!["pt".to_owned()],
        paused: true,
        ..AddTorrentRequest::default()
    };
    let outcome = client.add_torrent(&file_request).await.expect("file add");
    assert!(!outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(meta.info_hash.as_str()));

    let duplicate = client
        .add_torrent(&file_request)
        .await
        .expect("duplicate is idempotent");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.name.as_deref(), Some("Test.Movie.2024"));

    let torrents = client.list_torrents().await.expect("list");
    assert_eq!(torrents.len(), 2);
    let movie = torrents
        .iter()
        .find(|item| item.info_hash == meta.info_hash)
        .expect("movie listed");
    assert_eq!(movie.name, "Test.Movie.2024");
    assert_eq!(movie.status, omni_storage::DownloadStatus::Downloading);
    assert_eq!(movie.size_bytes, 2000);
    assert_eq!(movie.downloaded_bytes, 500);
    assert_eq!(movie.save_path, "/downloads");
    assert_eq!(movie.category.as_deref(), Some("movie"));
    assert_eq!(movie.tags, vec!["pt".to_owned()]);

    client.pause(&tref(&meta.info_hash)).await.expect("pause");
    client.resume(&tref(&meta.info_hash)).await.expect("resume");
    let update = DownloaderTaskUpdate {
        download_limit: Some(2048),
        upload_limit: Some(0),
        category: Some("anime".to_owned()),
        tags: Some(vec!["hd".to_owned()]),
        save_path: Some("/downloads/new".to_owned()),
        ratio_limit: Some(2.0),
        seeding_time_limit: Some(120),
    };
    client
        .update(&tref(&meta.info_hash), &update)
        .await
        .expect("update");
    let torrents = client.list_torrents().await.expect("list after update");
    let movie = torrents
        .iter()
        .find(|item| item.info_hash == meta.info_hash)
        .expect("movie listed");
    assert_eq!(movie.category.as_deref(), Some("anime"));
    assert_eq!(movie.save_path, "/downloads/new");
    assert_eq!(movie.tags, vec!["hd".to_owned()]);
    assert_eq!(movie.download_limit, Some(2048));
    assert_eq!(movie.upload_limit, None);
    assert_eq!(movie.ratio, 2.0);

    client
        .delete(&tref(&meta.info_hash), true)
        .await
        .expect("delete");
    let torrents = client.list_torrents().await.expect("list after delete");
    assert_eq!(torrents.len(), 1);
    assert_eq!(
        state.lock().expect("state").last_delete_files.as_deref(),
        Some("true")
    );
    let logins = state.lock().expect("state").login_count;
    assert_eq!(logins, 1, "session cached across requests");
    let debug = format!("{client:?}");
    assert!(!debug.contains(QB_PASSWORD));
    let requests = server.requests();
    let login = requests
        .iter()
        .find(|item| item.path == "/api/v2/auth/login")
        .expect("login recorded");
    assert!(String::from_utf8_lossy(&login.body).contains("password="));
    let multipart = requests
        .iter()
        .find(|item| {
            item.path == "/api/v2/torrents/add"
                && item
                    .headers
                    .get("content-type")
                    .is_some_and(|value| value.starts_with("multipart/form-data"))
        })
        .expect("multipart add recorded");
    assert!(find_subslice(&multipart.body, &bytes).is_some());
}

#[tokio::test]
async fn qbittorrent_preflight_blocks_ok_add_native_duplicate() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        always_ok_add: true,
        torrents: vec![qb_torrent(
            &MAGNET_A_HASH.to_ascii_uppercase(),
            "Native.Task",
            "/native",
            "native-cat",
            "native-tag",
        )],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("preflight duplicate");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(MAGNET_A_HASH));
    assert_eq!(outcome.name.as_deref(), Some("Native.Task"));
    let requests = server.requests();
    assert!(
        requests.iter().any(|item| {
            item.path == "/api/v2/torrents/info"
                && item.query_param("hashes").as_deref() == Some(MAGNET_A_HASH)
        }),
        "expected exact preflight query: {requests:?}"
    );
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/add"),
        "native duplicate must not issue POST add: {requests:?}"
    );
    let stored = state.lock().expect("state");
    assert_eq!(stored.torrents.len(), 1);
    assert_eq!(stored.torrents[0]["name"], "Native.Task");
    assert_eq!(stored.torrents[0]["save_path"], "/native");
    assert_eq!(stored.torrents[0]["category"], "native-cat");
    assert_eq!(stored.torrents[0]["tags"], "native-tag");
    assert_eq!(stored.torrents[0]["state"], "downloading");
}

#[tokio::test]
async fn qbittorrent_preflight_falls_back_to_truncated_v2_hash() {
    let prefix40 = "ab".repeat(20);
    let v2 = format!("{prefix40}{}", "cd".repeat(12));
    assert_eq!(v2.len(), 64);
    let mut existing = qb_torrent(
        &prefix40.to_ascii_uppercase(),
        "Native.V2",
        "/native",
        "native-cat",
        "native-tag",
    );
    existing["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        always_ok_add: true,
        torrents: vec![existing],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btmh:{v2}&dn=V2"
        ))),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("truncated v2 preflight");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(prefix40.as_str()));
    assert_eq!(outcome.name.as_deref(), Some("Native.V2"));
    let requests = server.requests();
    let info_queries: Vec<String> = requests
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .filter_map(|item| item.query_param("hashes"))
        .collect();
    assert_eq!(
        info_queries,
        vec![prefix40.clone()],
        "preflight must use one filtered request with the 40-char TorrentID"
    );
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/add"),
        "native duplicate must not issue POST add: {requests:?}"
    );
}

#[tokio::test]
async fn qbittorrent_preflight_checks_all_magnet_xt_candidates() {
    let v2 = "cd".repeat(32);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        always_ok_add: true,
        torrents: vec![qb_torrent(
            &MAGNET_A_HASH.to_ascii_uppercase(),
            "Native.Hybrid",
            "/native",
            "native-cat",
            "native-tag",
        )],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btmh:{v2}&xt=urn:btih:{MAGNET_A_HASH}&dn=Hybrid"
        ))),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("multi-xt preflight");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(MAGNET_A_HASH));
    assert_eq!(outcome.name.as_deref(), Some("Native.Hybrid"));
    let requests = server.requests();
    let info_queries: Vec<String> = requests
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .filter_map(|item| item.query_param("hashes"))
        .collect();
    assert_eq!(
        info_queries.len(),
        1,
        "one filtered request only: {info_queries:?}"
    );
    let query = &info_queries[0];
    assert!(query.contains(&v2[..40]), "must include v2 prefix: {query}");
    assert!(
        query.contains(MAGNET_A_HASH),
        "must include v1 hash: {query}"
    );
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/add"),
        "native duplicate must not issue POST add: {requests:?}"
    );
}

#[tokio::test]
async fn qbittorrent_preflight_detects_hybrid_torrent_by_v2_hash() {
    let bytes = hybrid_torrent_bytes("Hybrid.Movie");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let mut existing = qb_torrent(
        &truncated_v2.to_ascii_uppercase(),
        "Native.Hybrid",
        "/native",
        "native-cat",
        "native-tag",
    );
    existing["infohash_v1"] = json!(v1);
    existing["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        always_ok_add: true,
        torrents: vec![existing],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Torrent {
            bytes,
            filename: "hybrid.torrent".to_owned(),
        }),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("hybrid torrent preflight");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(truncated_v2.as_str()));
    assert_eq!(outcome.name.as_deref(), Some("Native.Hybrid"));
    let requests = server.requests();
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/add"),
        "hybrid duplicate must not issue POST add: {requests:?}"
    );
    let queries: Vec<String> = requests
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .filter_map(|item| item.query_param("hashes"))
        .collect();
    assert_eq!(queries.len(), 1, "one filtered request only: {queries:?}");
    let query = &queries[0];
    assert!(query.contains(&v1), "must include v1 hash: {query}");
    assert!(
        query.contains(&v2[..40]),
        "must include 40-char v2 TorrentID: {query}"
    );
}

#[tokio::test]
async fn qbittorrent_preflight_detects_btih_only_hybrid_magnet_via_infohash_fields() {
    let bytes = hybrid_torrent_bytes("Hybrid.Magnet");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let mut existing = qb_torrent(
        &truncated_v2.to_ascii_uppercase(),
        "Native.Hybrid",
        "/native",
        "native-cat",
        "native-tag",
    );
    existing["infohash_v1"] = json!(v1);
    existing["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        always_ok_add: true,
        torrents: vec![existing],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btih:{v1}&dn=Hybrid"
        ))),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("btih-only hybrid magnet preflight");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(truncated_v2.as_str()));
    assert_eq!(outcome.info_hash_v1.as_deref(), Some(v1.as_str()));
    assert_eq!(outcome.info_hash_v2.as_deref(), Some(v2.as_str()));
    assert_eq!(outcome.name.as_deref(), Some("Native.Hybrid"));
    let requests = server.requests();
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/add"),
        "hybrid duplicate must be caught in preflight before POST add (no merge_trackers side effect): {requests:?}"
    );
    let filtered_queries: Vec<String> = requests
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .filter_map(|item| item.query_param("hashes"))
        .collect();
    assert!(
        filtered_queries.contains(&v1),
        "must query by known v1 hash first: {filtered_queries:?}"
    );
    assert!(
        requests.iter().any(
            |item| item.path == "/api/v2/torrents/info" && item.query_param("hashes").is_none()
        ),
        "preflight must fall back once to unfiltered scan on faithful qB 5.x: {requests:?}"
    );
}

#[tokio::test]
async fn qbittorrent_accepted_add_uses_qb_torrent_id_as_canonical_hash() {
    let v2 = "ef".repeat(32);
    let truncated = v2[..40].to_owned();
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        truncate_v2_hash: true,
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!("magnet:?xt=urn:btmh:{v2}"))),
        ..AddTorrentRequest::default()
    };
    let outcome = client.add_torrent(&request).await.expect("v2 add");
    assert!(!outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(truncated.as_str()));
    assert_eq!(outcome.info_hash_v1, None);
    assert_eq!(outcome.info_hash_v2.as_deref(), Some(v2.as_str()));
    assert_eq!(outcome.name.as_deref(), Some("Magnet Title"));

    state.lock().expect("state").always_ok_add = true;
    let duplicate = client.add_torrent(&request).await.expect("v2 duplicate");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.info_hash.as_deref(), Some(truncated.as_str()));
    let add_posts = server
        .requests()
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/add")
        .count();
    assert_eq!(
        add_posts, 1,
        "second submission must use preflight duplicate"
    );
}

#[tokio::test]
async fn qbittorrent_v2_only_torrent_add_keeps_sha256_hash_and_uses_prefix_preflight() {
    let bytes = v2_only_torrent_bytes("V2.Only.Torrent");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    assert_eq!(meta.info_hash.len(), 64);
    assert_eq!(meta.info_hash_v2.as_deref(), Some(meta.info_hash.as_str()));
    let v2 = meta.info_hash.clone();
    let prefix = v2[..40].to_owned();

    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Torrent {
            bytes,
            filename: "v2-only.torrent".to_owned(),
        }),
        ..AddTorrentRequest::default()
    };
    let outcome = client.add_torrent(&request).await.expect("v2-only add");
    assert!(!outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(v2.as_str()));
    {
        let state = state.lock().expect("qb state");
        assert_eq!(state.torrents.len(), 1);
        assert_eq!(state.torrents[0]["hash"].as_str(), Some(v2.as_str()));
        assert_eq!(state.torrents[0]["name"].as_str(), Some("V2.Only.Torrent"));
    }
    let duplicate = client
        .add_torrent(&request)
        .await
        .expect("v2-only duplicate");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.info_hash.as_deref(), Some(v2.as_str()));
    let add_posts = server
        .requests()
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/add")
        .count();
    assert_eq!(add_posts, 1, "duplicate must not POST add again");
    let info_queries: Vec<String> = server
        .requests()
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .filter_map(|item| item.query_param("hashes"))
        .collect();
    assert!(
        !info_queries.is_empty() && info_queries.iter().all(|query| query == &prefix),
        "preflight must use the 40-char v2 TorrentID: {info_queries:?}"
    );
}

#[tokio::test]
async fn qbittorrent_v2_only_torrent_preflight_matches_truncated_torrent_id() {
    let bytes = v2_only_torrent_bytes("V2.Truncated");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    let v2 = meta.info_hash.clone();
    let truncated = v2[..40].to_owned();
    let mut existing = qb_torrent(
        &truncated,
        "Native.V2",
        "/native",
        "native-cat",
        "native-tag",
    );
    existing["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        always_ok_add: true,
        torrents: vec![existing],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Torrent {
            bytes,
            filename: "v2-truncated.torrent".to_owned(),
        }),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("truncated v2 preflight");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(truncated.as_str()));
    assert_eq!(outcome.info_hash_v2.as_deref(), Some(v2.as_str()));
    assert_eq!(outcome.name.as_deref(), Some("Native.V2"));
    let requests = server.requests();
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/add"),
        "duplicate must not POST add: {requests:?}"
    );
    let queries: Vec<String> = requests
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .filter_map(|item| item.query_param("hashes"))
        .collect();
    assert!(
        queries.iter().any(|query| query == &truncated),
        "40-char candidate prefix must be queried: {queries:?}"
    );
}

#[tokio::test]
async fn qbittorrent_rejects_multiple_btih_xt_before_add() {
    let first = MAGNET_A_HASH;
    let last = "fedcba9876543210fedcba9876543210fedcba98";
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btih:{first}&xt=urn:btih:{last}&dn=Last"
        ))),
        ..AddTorrentRequest::default()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("multi-btih magnet must be rejected");
    assert!(
        matches!(
            error,
            omni_clients::ClientError::Config(ref message)
                if message == "磁力链包含多个冲突的 info hash"
        ),
        "unexpected error: {error:?}"
    );
    assert!(
        server.requests().is_empty(),
        "rejected magnet must not reach qBittorrent"
    );
}

#[tokio::test]
async fn qbittorrent_btih_only_hybrid_metadata_migration_returns_current_torrent_id() {
    let bytes = hybrid_torrent_bytes("Hybrid.Migration");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btih:{v1}&dn=Hybrid"
        ))),
        ..AddTorrentRequest::default()
    };
    let first = client.add_torrent(&request).await.expect("first add");
    assert!(!first.duplicate);
    assert_eq!(first.info_hash.as_deref(), Some(v1.as_str()));

    {
        let mut state = state.lock().expect("state");
        state.torrents[0]["hash"] = json!(truncated_v2);
        state.torrents[0]["infohash_v1"] = json!(v1);
        state.torrents[0]["infohash_v2"] = json!(v2);
    }
    let second = client
        .add_torrent(&request)
        .await
        .expect("post-metadata duplicate");
    assert!(second.duplicate);
    assert_eq!(second.info_hash.as_deref(), Some(truncated_v2.as_str()));
    assert_eq!(second.info_hash_v1.as_deref(), Some(v1.as_str()));
    assert_eq!(second.info_hash_v2.as_deref(), Some(v2.as_str()));
    assert_eq!(
        client
            .resolve_info_hash(&tref(&v2))
            .await
            .expect("resolve 64-bit v2 key"),
        truncated_v2,
        "64-bit v2 key must resolve to qB's truncated TorrentID"
    );
    assert_eq!(
        state.lock().expect("state").torrents.len(),
        1,
        "duplicate btih magnet must not create a second torrent"
    );
}

#[tokio::test]
async fn qbittorrent_share_limits_use_current_truncated_v2_torrent_id() {
    let bytes = hybrid_torrent_bytes("Hybrid.ShareLimits");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let mut torrent = qb_torrent(&truncated_v2, "Hybrid.ShareLimits", "/downloads", "", "");
    torrent["infohash_v1"] = json!(v1);
    torrent["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![torrent],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let update = DownloaderTaskUpdate {
        ratio_limit: Some(2.0),
        ..DownloaderTaskUpdate::default()
    };
    client
        .update(&TorrentRef::new(v1.clone(), Some(v2.clone())), &update)
        .await
        .expect("share limits update");

    let requests = server.requests();
    let share = requests
        .iter()
        .find(|item| item.path == "/api/v2/torrents/setShareLimits")
        .expect("setShareLimits request");
    let form = form_map(&share.body);
    let expected_hashes = format!("{v1}|{truncated_v2}");
    assert_eq!(
        form.get("hashes").map(String::as_str),
        Some(expected_hashes.as_str()),
        "hybrid share limits must carry all known 40-char IDs including the remote TorrentID"
    );
}

#[tokio::test]
async fn qbittorrent_preflight_scans_full_response_beyond_display_limit() {
    let bytes = hybrid_torrent_bytes("Hybrid.2005");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let mut torrents: Vec<Value> = (0..2_000)
        .map(|index| {
            let hash = format!("{:040x}", index + 1);
            qb_torrent(&hash, "Filler", "/downloads", "", "")
        })
        .collect();
    let mut target = qb_torrent(&truncated_v2, "Hybrid.Deep", "/downloads", "", "");
    target["infohash_v1"] = json!(v1);
    target["infohash_v2"] = json!(v2);
    torrents.push(target);
    torrents.extend((2_001..2_005).map(|index| {
        let hash = format!("{:040x}", index);
        qb_torrent(&hash, "Trailing", "/downloads", "", "")
    }));
    assert_eq!(torrents.len(), 2_005);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents,
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btih:{v1}&dn=Hybrid.Deep"
        ))),
        ..AddTorrentRequest::default()
    };
    let outcome = client
        .add_torrent(&request)
        .await
        .expect("full response scan");
    assert!(outcome.duplicate);
    assert_eq!(outcome.info_hash.as_deref(), Some(truncated_v2.as_str()));
    assert_eq!(outcome.name.as_deref(), Some("Hybrid.Deep"));
    assert_eq!(
        state.lock().expect("state").torrents.len(),
        2_005,
        "duplicate hybrid must not create an extra torrent"
    );
}

#[tokio::test]
async fn qbittorrent_accepted_add_propagates_post_add_lookup_error() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        fail_info_after_add: true,
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        ..AddTorrentRequest::default()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("post-add lookup error must propagate");
    assert!(
        matches!(error, omni_clients::ClientError::Status { status: 500, .. }),
        "unexpected error: {error:?}"
    );
    let add_posts = server
        .requests()
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/add")
        .count();
    assert_eq!(add_posts, 1, "add happened before lookup failed");
}

#[tokio::test]
async fn qbittorrent_relogins_once_on_403_and_never_leaks_secrets() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        rotate_once: true,
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http.clone(),
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let version = client.test_connection().await.expect("relogin succeeds");
    assert_eq!(version, "v4.6.0");
    assert_eq!(state.lock().expect("state").login_count, 2);

    let always_state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-x".to_owned(),
        always_403: true,
        ..QbState::default()
    }));
    let always_server = MockServer::start(qb_handler(Arc::clone(&always_state))).await;
    let failing = DownloaderDriver::from_record(
        http.clone(),
        &record_with_id(
            2,
            DownloaderKind::Qbittorrent,
            &always_server.base_url(),
            QB_PASSWORD,
        ),
    )
    .expect("driver");
    let error = failing
        .test_connection()
        .await
        .expect_err("persistent 403 fails");
    assert_eq!(always_state.lock().expect("state").login_count, 2);
    let rendered = format!("{error} {error:?} {failing:?}");
    assert!(!rendered.contains(QB_PASSWORD));
    assert!(!rendered.contains("sid-x"));
    assert!(!rendered.contains("sid-1"));

    let wrong = DownloaderDriver::from_record(
        http,
        &record_with_id(
            3,
            DownloaderKind::Qbittorrent,
            &server.base_url(),
            "wrong-password-value",
        ),
    )
    .expect("driver");
    let error = wrong.test_connection().await.expect_err("wrong password");
    let rendered = format!("{error} {error:?} {wrong:?}");
    assert!(!rendered.contains("wrong-password-value"));
    assert!(!rendered.contains(QB_PASSWORD));
}

#[tokio::test]
async fn qbittorrent_concurrent_login_is_single_flight() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let (a, b, c, d) = tokio::join!(
        client.test_connection(),
        client.test_connection(),
        client.test_connection(),
        client.test_connection()
    );
    assert_eq!(a.expect("a"), "v4.6.0");
    assert_eq!(b.expect("b"), "v4.6.0");
    assert_eq!(c.expect("c"), "v4.6.0");
    assert_eq!(d.expect("d"), "v4.6.0");
    assert_eq!(
        state.lock().expect("state").login_count,
        1,
        "concurrent cold-start must log in once"
    );

    state.lock().expect("state").sid = "sid-2".to_owned();
    let (a, b, c, d) = tokio::join!(
        client.test_connection(),
        client.test_connection(),
        client.test_connection(),
        client.test_connection()
    );
    assert_eq!(a.expect("a"), "v4.6.0");
    assert_eq!(b.expect("b"), "v4.6.0");
    assert_eq!(c.expect("c"), "v4.6.0");
    assert_eq!(d.expect("d"), "v4.6.0");
    assert_eq!(
        state.lock().expect("state").login_count,
        2,
        "concurrent 403 must relogin once"
    );
}

#[tokio::test]
async fn qbittorrent_v5_stop_start_fallback() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        v5: true,
        torrents: vec![qb_torrent(
            "0123456789abcdef0123456789abcdef01234567",
            "Magnet Title",
            "/downloads",
            "",
            "",
        )],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let hash = "0123456789abcdef0123456789abcdef01234567";
    client.pause(&tref(hash)).await.expect("pause fallback");
    client.resume(&tref(hash)).await.expect("resume fallback");
    let paths = server.paths();
    assert!(paths.iter().any(|path| path.ends_with("/pause")));
    assert!(paths.iter().any(|path| path.ends_with("/stop")));
    assert!(paths.iter().any(|path| path.ends_with("/resume")));
    assert!(paths.iter().any(|path| path.ends_with("/start")));
    let torrents = client.list_torrents().await.expect("list");
    assert_eq!(torrents.len(), 1);
}

#[derive(Default)]
struct TrState {
    session: String,
    always_409: bool,
    next_id: i64,
    torrents: Vec<Value>,
    last_delete_local: Option<bool>,
}

fn tr_matches_ids(item: &Value, ids: &[Value]) -> bool {
    if ids.is_empty() {
        return true;
    }
    let item_id = item.get("id").and_then(Value::as_i64);
    let item_hash = item.get("hashString").and_then(Value::as_str);
    ids.iter().any(|id| {
        id.as_i64().is_some_and(|value| Some(value) == item_id)
            || id
                .as_str()
                .zip(item_hash)
                .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

fn tr_select_fields(item: &Value, fields: &[Value]) -> Value {
    if fields.is_empty() {
        return item.clone();
    }
    let Some(object) = item.as_object() else {
        return item.clone();
    };
    let mut selected = serde_json::Map::new();
    for field in fields {
        if let Some(name) = field.as_str() {
            if let Some(value) = object.get(name) {
                selected.insert(name.to_owned(), value.clone());
            }
        }
    }
    Value::Object(selected)
}

fn tr_handler(state: Arc<Mutex<TrState>>) -> impl Fn(&MockRequest) -> MockResponse + Send + Sync {
    move |request| {
        let mut state = state.lock().expect("tr state lock");
        let expected_auth = format!("Basic {}", STANDARD.encode(format!("admin:{TR_PASSWORD}")));
        if request.headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str())
        {
            return MockResponse::text(401, "Unauthorized");
        }
        if request.path != "/transmission/rpc" {
            return MockResponse::text(404, "Not Found");
        }
        let session_ok = request
            .headers
            .get("x-transmission-session-id")
            .is_some_and(|value| value == &state.session);
        if state.always_409 || !session_ok {
            return MockResponse::text(409, "409: Conflict")
                .header("X-Transmission-Session-Id", &state.session);
        }
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        let method = payload["method"].as_str().unwrap_or("");
        let arguments = payload.get("arguments").cloned().unwrap_or(Value::Null);
        let success = |value: Value| {
            MockResponse::json(200, json!({"result": "success", "arguments": value}))
        };
        match method {
            "session-get" => success(json!({"version": "4.0.6"})),
            "torrent-add" => {
                let (hash, name) =
                    if let Some(metainfo) = arguments.get("metainfo").and_then(Value::as_str) {
                        let bytes = STANDARD.decode(metainfo).expect("base64 metainfo");
                        let meta = parse_torrent(&bytes).expect("torrent parse");
                        (meta.info_hash, meta.name)
                    } else {
                        let link = arguments
                            .get("filename")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        (
                            parse_magnet_infohash(link).expect("magnet hash"),
                            "Magnet Title".to_owned(),
                        )
                    };
                if let Some(existing) = state
                    .torrents
                    .iter()
                    .find(|item| item["hashString"].as_str() == Some(hash.as_str()))
                {
                    return success(json!({"torrent-duplicate": existing}));
                }
                state.next_id += 1;
                let id = state.next_id;
                let status = if arguments.get("paused").and_then(Value::as_bool) == Some(true) {
                    0
                } else {
                    4
                };
                let entry = json!({
                    "id": id,
                    "hashString": hash,
                    "name": name,
                    "status": status,
                    "percentDone": 0.25,
                    "rateDownload": 1000,
                    "rateUpload": 200,
                    "eta": 60,
                    "totalSize": 2000,
                    "downloadDir": arguments.get("download-dir").and_then(Value::as_str).unwrap_or("/downloads"),
                    // 真实 Transmission 3.00 的 torrent-add 忽略 labels / seedRatioLimit / seedRatioMode。
                    "labels": [],
                    "uploadRatio": 0.5,
                    "error": 0,
                    "errorString": "",
                    "addedDate": 1_700_000_000,
                    "doneDate": 0,
                    "downloadLimit": 0,
                    "uploadLimit": 0,
                    "downloadLimited": false,
                    "uploadLimited": false,
                    "peersSendingToUs": 2,
                    "peersGettingFromUs": 1,
                    "isFinished": false
                });
                state.torrents.push(entry.clone());
                success(json!({"torrent-added": entry}))
            }
            "torrent-get" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let fields = arguments
                    .get("fields")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let torrents: Vec<Value> = state
                    .torrents
                    .iter()
                    .filter(|item| tr_matches_ids(item, &ids))
                    .map(|item| tr_select_fields(item, &fields))
                    .collect();
                success(json!({"torrents": torrents}))
            }
            "torrent-stop" | "torrent-start" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let status = if method == "torrent-stop" { 0 } else { 4 };
                for item in &mut state.torrents {
                    if tr_matches_ids(item, &ids) {
                        item["status"] = json!(status);
                    }
                }
                success(json!({}))
            }
            "torrent-remove" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                state.last_delete_local =
                    arguments.get("delete-local-data").and_then(Value::as_bool);
                state.torrents.retain(|item| !tr_matches_ids(item, &ids));
                success(json!({}))
            }
            "torrent-set" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for item in &mut state.torrents {
                    if !tr_matches_ids(item, &ids) {
                        continue;
                    }
                    if let Some(limited) = arguments.get("downloadLimited").and_then(Value::as_bool)
                    {
                        item["downloadLimited"] = json!(limited);
                    }
                    if let Some(limit) = arguments.get("downloadLimit").and_then(Value::as_i64) {
                        item["downloadLimit"] = json!(limit);
                    }
                    if let Some(limited) = arguments.get("uploadLimited").and_then(Value::as_bool) {
                        item["uploadLimited"] = json!(limited);
                    }
                    if let Some(limit) = arguments.get("uploadLimit").and_then(Value::as_i64) {
                        item["uploadLimit"] = json!(limit);
                    }
                    if let Some(labels) = arguments.get("labels").cloned() {
                        item["labels"] = labels;
                    }
                    if let Some(ratio) = arguments.get("seedRatioLimit").and_then(Value::as_f64) {
                        item["seedRatioLimit"] = json!(ratio);
                    }
                    if let Some(mode) = arguments.get("seedRatioMode").and_then(Value::as_i64) {
                        item["seedRatioMode"] = json!(mode);
                    }
                }
                success(json!({}))
            }
            "torrent-set-location" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let location = arguments.get("location").cloned().unwrap_or(json!(""));
                for item in &mut state.torrents {
                    if tr_matches_ids(item, &ids) {
                        item["downloadDir"] = location.clone();
                    }
                }
                success(json!({}))
            }
            _ => MockResponse::json(
                200,
                json!({"result": "method not allowed", "arguments": {}}),
            ),
        }
    }
}

#[tokio::test]
async fn transmission_handshake_basic_auth_add_duplicate_and_control_flow() {
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http.clone(),
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("driver");
    assert_eq!(client.test_connection().await.expect("version"), "4.0.6");
    let requests = server.requests();
    assert!(requests.len() >= 2, "409 handshake then retry");
    assert!(
        !requests[0]
            .headers
            .contains_key("x-transmission-session-id")
    );
    assert_eq!(
        requests[1]
            .headers
            .get("x-transmission-session-id")
            .map(String::as_str),
        Some("tr-session-1")
    );
    let expected_auth = format!("Basic {}", STANDARD.encode(format!("admin:{TR_PASSWORD}")));
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some(expected_auth.as_str())
    );

    let magnet = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        save_path: Some("/downloads".to_owned()),
        category: None,
        tags: vec!["pt".to_owned()],
        paused: false,
        ratio_limit: Some(1.5),
        seeding_time_limit: None,
        download_limit: Some(1024),
        upload_limit: None,
    };
    let added = client.add_torrent(&magnet).await.expect("magnet add");
    assert!(!added.duplicate);
    assert_eq!(
        added.info_hash.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    let raw_limit = state
        .lock()
        .expect("state")
        .torrents
        .iter()
        .find(|item| {
            item["hashString"].as_str() == Some("0123456789abcdef0123456789abcdef01234567")
        })
        .map(|item| {
            (
                item["downloadLimited"].as_bool(),
                item["downloadLimit"].as_i64(),
            )
        })
        .expect("magnet stored");
    assert_eq!(raw_limit, (Some(true), Some(1)));
    let duplicate_request = AddTorrentRequest {
        download_limit: Some(1_048_576),
        upload_limit: Some(1_048_576),
        ..magnet.clone()
    };
    let duplicate = client
        .add_torrent(&duplicate_request)
        .await
        .expect("duplicate add");
    assert!(duplicate.duplicate);
    let raw_after = state
        .lock()
        .expect("state")
        .torrents
        .iter()
        .find(|item| {
            item["hashString"].as_str() == Some("0123456789abcdef0123456789abcdef01234567")
        })
        .map(|item| {
            (
                item["downloadLimited"].as_bool(),
                item["downloadLimit"].as_i64(),
                item["uploadLimited"].as_bool(),
            )
        })
        .expect("magnet stored");
    assert_eq!(
        raw_after,
        (Some(true), Some(1), Some(false)),
        "duplicate add must not touch existing limits"
    );

    let bytes = torrent_bytes("Test.Show.S01");
    let meta = parse_torrent(&bytes).expect("parse");
    let file_request = AddTorrentRequest {
        source: Some(TorrentSource::Torrent {
            bytes,
            filename: "show.torrent".to_owned(),
        }),
        paused: true,
        tags: vec!["anime".to_owned()],
        download_limit: Some(1_048_576),
        upload_limit: Some(1024),
        ..AddTorrentRequest::default()
    };
    let added = client.add_torrent(&file_request).await.expect("file add");
    assert!(!added.duplicate);
    assert_eq!(added.info_hash.as_deref(), Some(meta.info_hash.as_str()));
    let raw_file_limits = state
        .lock()
        .expect("state")
        .torrents
        .iter()
        .find(|item| item["hashString"].as_str() == Some(meta.info_hash.as_str()))
        .map(|item| {
            (
                item["downloadLimited"].as_bool(),
                item["downloadLimit"].as_i64(),
                item["uploadLimited"].as_bool(),
                item["uploadLimit"].as_i64(),
            )
        })
        .expect("file torrent stored");
    assert_eq!(
        raw_file_limits,
        (Some(true), Some(1048), Some(true), Some(1)),
        "RPC limits are KB/s"
    );

    let torrents = client.list_torrents().await.expect("list");
    assert_eq!(torrents.len(), 2);
    let show = torrents
        .iter()
        .find(|item| item.info_hash == meta.info_hash)
        .expect("show listed");
    assert_eq!(show.status, omni_storage::DownloadStatus::Paused);
    assert_eq!(show.tags, vec!["anime".to_owned()]);
    assert_eq!(show.download_limit, Some(1_048_000));
    assert_eq!(show.upload_limit, Some(1000));

    client.pause(&tref(&meta.info_hash)).await.expect("pause");
    client.resume(&tref(&meta.info_hash)).await.expect("resume");
    let update = DownloaderTaskUpdate {
        download_limit: Some(2048),
        upload_limit: Some(0),
        category: None,
        tags: Some(vec!["hd".to_owned()]),
        save_path: Some("/downloads/moved".to_owned()),
        ratio_limit: Some(2.0),
        seeding_time_limit: None,
    };
    client
        .update(&tref(&meta.info_hash), &update)
        .await
        .expect("update");
    let torrents = client.list_torrents().await.expect("list after update");
    let show = torrents
        .iter()
        .find(|item| item.info_hash == meta.info_hash)
        .expect("show listed");
    assert_eq!(show.download_limit, Some(2000));
    assert_eq!(show.upload_limit, None);
    assert_eq!(show.tags, vec!["hd".to_owned()]);
    assert_eq!(show.save_path, "/downloads/moved");
    assert_eq!(show.ratio, 0.5);
    let raw_after_update = state
        .lock()
        .expect("state")
        .torrents
        .iter()
        .find(|item| item["hashString"].as_str() == Some(meta.info_hash.as_str()))
        .map(|item| {
            (
                item["seedRatioLimit"].as_f64(),
                item["seedRatioMode"].as_i64(),
            )
        })
        .expect("show stored");
    assert_eq!(
        raw_after_update,
        (Some(2.0), Some(1)),
        "seedRatioLimit/seedRatioMode must be recorded separately from uploadRatio"
    );

    client
        .delete(&tref(&meta.info_hash), true)
        .await
        .expect("delete");
    assert_eq!(state.lock().expect("state").last_delete_local, Some(true));
    assert_eq!(client.list_torrents().await.expect("list").len(), 1);

    let debug = format!("{client:?}");
    assert!(!debug.contains(TR_PASSWORD));
    assert!(!debug.contains("Basic "));
    let requests = server.requests();
    assert!(requests.iter().all(|request| {
        request.headers.get("authorization").map(String::as_str) != Some("Bearer secret")
    }));
}

#[tokio::test]
async fn transmission_handshake_retries_at_most_once_and_redacts_auth() {
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        always_409: true,
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http.clone(),
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("driver");
    let error = client
        .test_connection()
        .await
        .expect_err("persistent 409 fails");
    assert_eq!(server.request_count(), 2, "one handshake retry only");
    let rendered = format!("{error} {error:?} {client:?}");
    assert!(!rendered.contains(TR_PASSWORD));
    assert!(!rendered.contains("Basic "));
    let encoded = STANDARD.encode(format!("admin:{TR_PASSWORD}"));
    assert!(!rendered.contains(&encoded));

    let wrong = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            "wrong-tr-password",
        ),
    )
    .expect("driver");
    let error = wrong.test_connection().await.expect_err("wrong auth");
    let rendered = format!("{error} {error:?} {wrong:?}");
    assert!(!rendered.contains("wrong-tr-password"));
    assert!(!rendered.contains("Basic "));
}

#[tokio::test]
async fn transmission_v2_only_torrent_add_keeps_sha256_hash() {
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("driver");
    let bytes = v2_only_torrent_bytes("V2.Transmission");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    let v2 = meta.info_hash.clone();
    assert_eq!(v2.len(), 64);
    assert_eq!(meta.info_hash_v2.as_deref(), Some(v2.as_str()));
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Torrent {
            bytes,
            filename: "v2-only.torrent".to_owned(),
        }),
        ..AddTorrentRequest::default()
    };
    let added = client
        .add_torrent(&request)
        .await
        .expect("v2-only file add");
    assert!(!added.duplicate);
    assert_eq!(added.info_hash.as_deref(), Some(v2.as_str()));
    assert_eq!(added.name.as_deref(), Some("V2.Transmission"));
    {
        let state = state.lock().expect("tr state");
        assert_eq!(state.torrents.len(), 1);
        assert_eq!(state.torrents[0]["hashString"].as_str(), Some(v2.as_str()));
    }
    let duplicate = client
        .add_torrent(&request)
        .await
        .expect("v2-only duplicate");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.info_hash.as_deref(), Some(v2.as_str()));
    assert_eq!(state.lock().expect("tr state").torrents.len(), 1);
}

#[tokio::test]
async fn transmission_list_details_fetches_base_then_files_in_batches() {
    const TORRENT_COUNT: usize = 250;
    let handler = move |request: &MockRequest| {
        if request.path != "/transmission/rpc" {
            return MockResponse::text(404, "Not Found");
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if body["method"].as_str() != Some("torrent-get") {
            return MockResponse::json(200, json!({"result": "success", "arguments": {}}));
        }
        let fields: Vec<&str> = body["arguments"]["fields"]
            .as_array()
            .map(|fields| fields.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let wants_files = fields.contains(&"files");
        let requested_ids: Vec<i64> = body["arguments"]["ids"]
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let selected: Vec<i64> = if wants_files && !requested_ids.is_empty() {
            requested_ids
        } else {
            (1..=TORRENT_COUNT as i64).collect()
        };
        let torrents: Vec<Value> = selected
            .into_iter()
            .map(|id| {
                if wants_files {
                    json!({
                        "id": id,
                        "files": [{"name": "movie.mkv", "length": 100, "bytesCompleted": 100}],
                        "fileStats": [{"bytesCompleted": 100}]
                    })
                } else {
                    json!({
                        "id": id,
                        "hashString": format!("{id:040x}"),
                        "name": format!("Torrent {id}"),
                        "status": 6,
                        "percentDone": 1.0,
                        "totalSize": 100,
                        "uploadRatio": 2.0,
                        "secondsSeeding": 288_000,
                        "downloadDir": "/downloads",
                        "error": 0
                    })
                }
            })
            .collect();
        MockResponse::json(
            200,
            json!({"result": "success", "arguments": {"torrents": torrents}}),
        )
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("transmission driver");
    let details = client.list_torrent_details().await.expect("list details");
    assert_eq!(details.len(), TORRENT_COUNT);
    assert_eq!(details[0].files.len(), 1);
    assert_eq!(details[0].files[0].relative_path, "movie.mkv");
    assert_eq!(details[0].save_path, "/downloads");
    assert!(details[0].is_seeding);

    let mut base_requests = 0usize;
    let mut batch_requests: Vec<Vec<i64>> = Vec::new();
    for request in server.requests() {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if body["method"].as_str() != Some("torrent-get") {
            continue;
        }
        let fields: Vec<&str> = body["arguments"]["fields"]
            .as_array()
            .map(|fields| fields.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if fields.contains(&"files") || fields.contains(&"fileStats") {
            assert!(fields.contains(&"files"));
            assert!(fields.contains(&"fileStats"));
            let ids: Vec<i64> = body["arguments"]["ids"]
                .as_array()
                .expect("batch ids")
                .iter()
                .filter_map(Value::as_i64)
                .collect();
            assert!(
                ids.len() <= 100,
                "batch must not exceed 100 torrent ids: {}",
                ids.len()
            );
            batch_requests.push(ids);
        } else {
            assert!(
                !fields.contains(&"files") && !fields.contains(&"fileStats"),
                "base request must not include files/fileStats"
            );
            base_requests += 1;
        }
    }
    assert_eq!(base_requests, 1, "exactly one lightweight base request");
    batch_requests.sort_by_key(Vec::len);
    let batch_sizes: Vec<usize> = batch_requests.iter().map(Vec::len).collect();
    assert_eq!(batch_sizes, vec![50, 100, 100]);
    let total_ids: usize = batch_sizes.iter().sum();
    assert_eq!(total_ids, TORRENT_COUNT);
}

#[tokio::test]
async fn transmission_file_batch_budget_aborts_before_later_batches() {
    const TORRENT_COUNT: usize = 150;
    const FILES_PER_TORRENT: usize = 10_001;
    let handler = move |request: &MockRequest| {
        if request.path != "/transmission/rpc" {
            return MockResponse::text(404, "Not Found");
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if body["method"].as_str() != Some("torrent-get") {
            return MockResponse::json(200, json!({"result": "success", "arguments": {}}));
        }
        let fields: Vec<&str> = body["arguments"]["fields"]
            .as_array()
            .map(|fields| fields.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let wants_files = fields.contains(&"files") || fields.contains(&"fileStats");
        if wants_files {
            let files: Vec<Value> = (0..FILES_PER_TORRENT)
                .map(|_| json!({"name": "a"}))
                .collect();
            return MockResponse::json(
                200,
                json!({
                    "result": "success",
                    "arguments": {"torrents": [{"id": 1, "files": files, "fileStats": []}]}
                }),
            );
        }
        let torrents: Vec<Value> = (1..=TORRENT_COUNT as i64)
            .map(|id| {
                json!({
                    "id": id,
                    "hashString": format!("{id:040x}"),
                    "name": format!("Torrent {id}"),
                    "status": 6,
                    "percentDone": 1.0,
                    "totalSize": 100,
                    "uploadRatio": 2.0,
                    "secondsSeeding": 288_000,
                    "downloadDir": "/downloads",
                    "error": 0
                })
            })
            .collect();
        MockResponse::json(
            200,
            json!({"result": "success", "arguments": {"torrents": torrents}}),
        )
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("transmission driver");
    let error = client
        .list_torrent_details()
        .await
        .expect_err("single torrent file count must exceed snapshot limit");
    assert!(
        matches!(
            error,
            omni_clients::ClientError::SnapshotLimit {
                limit: "torrent file count"
            }
        ),
        "unexpected error: {error:?}"
    );

    let mut base_requests = 0usize;
    let mut batch_requests = 0usize;
    for request in server.requests() {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if body["method"].as_str() != Some("torrent-get") {
            continue;
        }
        let fields: Vec<&str> = body["arguments"]["fields"]
            .as_array()
            .map(|fields| fields.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if fields.contains(&"files") || fields.contains(&"fileStats") {
            batch_requests += 1;
        } else {
            base_requests += 1;
        }
    }
    assert_eq!(base_requests, 1, "exactly one lightweight base request");
    assert_eq!(
        batch_requests, 1,
        "oversized first file batch must abort without fetching later batches"
    );
}

#[tokio::test]
async fn transmission_missing_files_batch_is_invalid_response() {
    let handler = |request: &MockRequest| {
        if request.path != "/transmission/rpc" {
            return MockResponse::text(404, "Not Found");
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if body["method"].as_str() != Some("torrent-get") {
            return MockResponse::json(200, json!({"result": "success", "arguments": {}}));
        }
        let fields: Vec<&str> = body["arguments"]["fields"]
            .as_array()
            .map(|fields| fields.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let wants_files = fields.contains(&"files") || fields.contains(&"fileStats");
        if wants_files {
            // 只返回 id 1 的文件批次，id 2 缺失。
            return MockResponse::json(
                200,
                json!({
                    "result": "success",
                    "arguments": {"torrents": [{
                        "id": 1,
                        "files": [{"name": "movie.mkv", "length": 100, "bytesCompleted": 100}],
                        "fileStats": [{"bytesCompleted": 100}]
                    }]}
                }),
            );
        }
        let torrents: Vec<Value> = (1..=2_i64)
            .map(|id| {
                json!({
                    "id": id,
                    "hashString": format!("{id:040x}"),
                    "name": format!("Torrent {id}"),
                    "status": 6,
                    "percentDone": 1.0,
                    "totalSize": 100,
                    "uploadRatio": 2.0,
                    "secondsSeeding": 288_000,
                    "downloadDir": "/downloads",
                    "error": 0
                })
            })
            .collect();
        MockResponse::json(
            200,
            json!({"result": "success", "arguments": {"torrents": torrents}}),
        )
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("transmission driver");
    let error = client
        .list_torrent_details()
        .await
        .expect_err("missing files batch must not be treated as an empty file list");
    match error {
        omni_clients::ClientError::InvalidResponse(message) => {
            assert!(message.contains("snapshot incomplete"), "{message}");
            assert!(message.contains("missing files batch"), "{message}");
            assert!(!message.contains(TR_PASSWORD), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let batch_ids: Vec<Vec<i64>> = server
        .requests()
        .into_iter()
        .filter_map(|request| {
            let body: Value = serde_json::from_slice(&request.body).ok()?;
            if body["method"].as_str() != Some("torrent-get") {
                return None;
            }
            let fields: Vec<&str> = body["arguments"]["fields"]
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if !fields.contains(&"files") && !fields.contains(&"fileStats") {
                return None;
            }
            body["arguments"]["ids"]
                .as_array()
                .map(|ids| ids.iter().filter_map(Value::as_i64).collect::<Vec<i64>>())
        })
        .collect();
    assert_eq!(batch_ids, vec![vec![1, 2]]);
}

#[tokio::test]
async fn qbittorrent_snapshot_file_limit_returns_snapshot_limit() {
    const TORRENT_COUNT: usize = 6;
    const FILES_PER_TORRENT: usize = 10_000;
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=snapshot; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => {
            let torrents: Vec<Value> = (1..=TORRENT_COUNT)
                .map(|index| {
                    json!({
                        "hash": format!("{index:040x}"),
                        "name": format!("Torrent {index}"),
                        "state": "uploading",
                        "progress": 1.0,
                        "size": 1,
                        "total_size": 1,
                        "save_path": "/downloads",
                        "ratio": 2.0,
                        "seeding_time": 288_000
                    })
                })
                .collect();
            MockResponse::json(200, json!(torrents))
        }
        "/api/v2/torrents/files" => {
            let files: Vec<Value> = (0..FILES_PER_TORRENT)
                .map(|index| {
                    json!({
                        "name": format!("f{index:05}.mkv"),
                        "size": 1,
                        "progress": 1.0,
                        "bytesCompleted": 1
                    })
                })
                .collect();
            MockResponse::json(200, json!(files))
        }
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("qbittorrent driver");
    let error = client
        .list_torrent_details()
        .await
        .expect_err("aggregate file count must exceed snapshot limit");
    assert!(
        matches!(
            error,
            omni_clients::ClientError::SnapshotLimit {
                limit: "total file count"
            }
        ),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn qb_info_allows_160mib_but_other_endpoints_keep_4mib_limit() {
    let mut big = qb_torrent(MAGNET_A_HASH, "Big.Info", "/downloads", "", "");
    big["pad"] = json!("x".repeat(5 * 1024 * 1024));
    let info_body = serde_json::to_vec(&json!([big])).expect("info json");
    let info_body = Arc::new(info_body);
    let version_body = vec![b'v'; MAX_RESPONSE_BYTES + 1];
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200).body(info_body.as_ref().clone()),
        "/api/v2/app/version" => MockResponse::new(200).body(version_body.clone()),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http.clone(),
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrents = client.list_torrents().await.expect("large info response");
    assert_eq!(torrents.len(), 1);

    let error = client
        .test_connection()
        .await
        .expect_err("version endpoint must keep 4 MiB limit");
    assert!(matches!(
        error,
        omni_clients::ClientError::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES
    ));

    let huge_handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200)
            .header(
                "Content-Length",
                &(MAX_TORRENT_INFO_RESPONSE_BYTES + 1).to_string(),
            )
            .body(Vec::new()),
        _ => MockResponse::text(404, "Not Found"),
    };
    let huge = MockServer::start(huge_handler).await;
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &huge.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let error = client
        .list_torrents()
        .await
        .expect_err("info over 160 MiB must be rejected by Content-Length");
    assert!(matches!(
        error,
        omni_clients::ClientError::ResponseTooLarge { limit }
            if limit == MAX_TORRENT_INFO_RESPONSE_BYTES
    ));
}

#[tokio::test]
async fn qb_list_torrents_requests_10001_and_does_not_truncate_at_2000() {
    let body = Arc::new(
        serde_json::to_vec(
            &(0..2_500)
                .map(|index| {
                    qb_torrent(
                        &format!("{index:040x}"),
                        &format!("Torrent.{index}"),
                        "/downloads",
                        "",
                        "",
                    )
                })
                .collect::<Vec<_>>(),
        )
        .expect("torrent list json"),
    );
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200).body(body.as_ref().clone()),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrents = client.list_torrents().await.expect("list");
    assert_eq!(torrents.len(), 2_500);
    let requests = server.requests();
    let info = requests
        .iter()
        .find(|item| item.path == "/api/v2/torrents/info")
        .expect("info request");
    assert_eq!(info.query_param("limit").as_deref(), Some("10001"));
}

#[tokio::test]
async fn qb_list_torrent_details_uses_include_files_without_fallback() {
    let torrents: Vec<Value> = (0..2_500)
        .map(|index| {
            let mut item = qb_torrent(
                &format!("{index:040x}"),
                &format!("Torrent.{index}"),
                "/downloads",
                "",
                "",
            );
            item["files"] = json!([
                {"name": "folder/movie.mkv", "size": 100, "progress": 1.0},
                {"name": "folder/subtitle.srt", "size": 10, "progress": 1.0}
            ]);
            item
        })
        .collect();
    let body = Arc::new(serde_json::to_vec(&torrents).expect("details json"));
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200).body(body.as_ref().clone()),
        "/api/v2/torrents/files" => MockResponse::text(500, "fallback must not be called"),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let details = client.list_torrent_details().await.expect("details");
    assert_eq!(details.len(), 2_500);
    assert_eq!(details[0].files.len(), 2);
    assert_eq!(details[0].raw_file_count, 2);
    let requests = server.requests();
    let info = requests
        .iter()
        .find(|item| item.path == "/api/v2/torrents/info")
        .expect("info request");
    assert_eq!(info.query_param("includeFiles").as_deref(), Some("true"));
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/files")
    );
}

#[tokio::test]
async fn qb_include_files_enforces_per_torrent_and_total_snapshot_budget() {
    let mut item = qb_torrent(MAGNET_A_HASH, "Many.Files", "/downloads", "", "");
    item["files"] = json!(
        (0..10_001)
            .map(|index| json!({"name": format!("f{index}.bin"), "size": 1, "progress": 1.0}))
            .collect::<Vec<_>>()
    );
    let body = Arc::new(serde_json::to_vec(&json!([item])).expect("files json"));
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200).body(body.as_ref().clone()),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let error = client
        .list_torrent_details()
        .await
        .expect_err("per-torrent file limit");
    assert!(matches!(
        error,
        omni_clients::ClientError::SnapshotLimit {
            limit: "torrent file count"
        }
    ));

    let torrents: Vec<Value> = (0..6)
        .map(|torrent| {
            let mut item = qb_torrent(
                &format!("{torrent:040x}"),
                &format!("Many.{torrent}"),
                "/downloads",
                "",
                "",
            );
            item["files"] = json!(
                (0..10_000)
                    .map(
                        |index| json!({"name": format!("f{index}.bin"), "size": 1, "progress": 1.0})
                    )
                    .collect::<Vec<_>>()
            );
            item
        })
        .collect();
    let body = Arc::new(serde_json::to_vec(&torrents).expect("total files json"));
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200).body(body.as_ref().clone()),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let error = client
        .list_torrent_details()
        .await
        .expect_err("total file budget");
    assert!(matches!(
        error,
        omni_clients::ClientError::SnapshotLimit {
            limit: "total file count"
        }
    ));
}

#[tokio::test]
async fn qb_update_replaces_tags_by_set_and_uses_one_preflight_get() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![qb_torrent(MAGNET_A_HASH, "Tags", "/downloads", "", "pt,4k")],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrent = tref(MAGNET_A_HASH);
    client
        .update(
            &torrent,
            &DownloaderTaskUpdate {
                tags: Some(vec!["hd".to_owned()]),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect("replace tags");
    assert_eq!(
        state.lock().expect("state").torrents[0]["tags"],
        json!("hd")
    );
    let requests = server.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|item| item.path == "/api/v2/torrents/info")
            .count(),
        1,
        "update must share one filtered preflight GET"
    );
    assert!(
        requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/addTags")
    );
    assert!(
        requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/removeTags")
    );

    client
        .update(
            &torrent,
            &DownloaderTaskUpdate {
                tags: Some(Vec::new()),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect("clear tags");
    assert_eq!(state.lock().expect("state").torrents[0]["tags"], json!(""));
}

#[tokio::test]
async fn qb_missing_torrent_control_returns_not_found_and_delete_stays_idempotent() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrent = tref(MAGNET_A_HASH);
    assert!(matches!(
        client.pause(&torrent).await,
        Err(omni_clients::ClientError::NotFound(_))
    ));
    assert!(matches!(
        client.resume(&torrent).await,
        Err(omni_clients::ClientError::NotFound(_))
    ));
    assert!(matches!(
        client
            .update(
                &torrent,
                &DownloaderTaskUpdate {
                    tags: Some(vec!["hd".to_owned()]),
                    ..DownloaderTaskUpdate::default()
                }
            )
            .await,
        Err(omni_clients::ClientError::NotFound(_))
    ));
    client
        .delete(&torrent, false)
        .await
        .expect("missing torrent delete must stay idempotent");
    let requests = server.requests();
    assert_eq_count(&requests, "/api/v2/torrents/info", 5);
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/delete")
    );
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/pause")
    );
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/resume")
    );
}

fn assert_eq_count(requests: &[MockRequest], path: &str, expected: usize) {
    assert_eq!(
        requests.iter().filter(|item| item.path == path).count(),
        expected,
        "unexpected request count for {path}"
    );
}

#[tokio::test]
async fn qb_hybrid_control_actions_carry_both_known_ids() {
    let v1 = "11".repeat(20);
    let v2 = "22".repeat(32);
    let truncated = v2[..40].to_owned();
    let mut item = qb_torrent(&truncated, "Hybrid", "/downloads", "", "");
    item["infohash_v1"] = json!(v1);
    item["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![item],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrent = TorrentRef::new(v1.clone(), Some(v2.clone()));
    client.pause(&torrent).await.expect("pause hybrid");
    let requests = server.requests();
    let pause = requests
        .iter()
        .find(|item| item.path == "/api/v2/torrents/pause")
        .expect("pause request");
    let form = form_map(&pause.body);
    assert_eq!(
        form.get("hashes").map(String::as_str),
        Some(format!("{v1}|{truncated}").as_str())
    );
    assert_eq!(
        state.lock().expect("state").torrents[0]["state"],
        json!("pausedDL")
    );
}

#[tokio::test]
async fn qb_joined_cookie_segments_are_redacted_from_errors() {
    let handler = |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=topsecret; Path=/")
            .header("Set-Cookie", "theme=hiddenvalue; Path=/"),
        "/api/v2/app/version" => {
            MockResponse::text(500, "failed with SID=topsecret and theme=hiddenvalue")
        }
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let error = client.test_connection().await.expect_err("500");
    let text = format!("{error:?} {error}");
    assert!(!text.contains("topsecret"), "{text}");
    assert!(!text.contains("hiddenvalue"), "{text}");
}

#[tokio::test]
async fn qb_login_collects_multiple_custom_cookies_and_rejects_empty_cookie_set() {
    let handler = |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "theme=dark; Path=/")
            .header("Set-Cookie", "SID=sid-old; Path=/")
            .header("Set-Cookie", "extra=1; Path=/"),
        "/api/v2/app/version" => {
            if request.headers.get("cookie").map(String::as_str)
                != Some("SID=sid-old; theme=dark; extra=1")
            {
                return MockResponse::text(403, "Forbidden");
            }
            MockResponse::text(200, "v4.6.7")
        }
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http.clone(),
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    assert_eq!(
        client.test_connection().await.expect("custom cookies"),
        "v4.6.7"
    );

    let handler = |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => MockResponse::text(200, "Ok.")
            .header("Set-Cookie", "SID=; Path=/")
            .header("Set-Cookie", "noequals; Path=/")
            .header("Set-Cookie", "empty=; Path=/"),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let error = client
        .test_connection()
        .await
        .expect_err("no valid cookie must fail");
    assert!(matches!(
        error,
        omni_clients::ClientError::InvalidResponse(_)
    ));
}

#[tokio::test]
async fn qb_negative_finite_ratio_maps_to_infinite_flag() {
    let mut item = qb_torrent(MAGNET_A_HASH, "Infinite", "/downloads", "", "");
    item["ratio"] = json!(-1.0);
    let body = Arc::new(serde_json::to_vec(&json!([item])).expect("ratio json"));
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=sid-1; HttpOnly; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::new(200).body(body.as_ref().clone()),
        "/api/v2/torrents/files" => MockResponse::json(200, json!([])),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrents = client.list_torrents().await.expect("list");
    assert_eq!(torrents[0].ratio, 0.0);
    assert!(torrents[0].ratio_infinite);
    let details = client.list_torrent_details().await.expect("details");
    assert_eq!(details[0].ratio, 0.0);
    assert!(details[0].ratio_infinite);
}

#[tokio::test]
async fn qb_resolve_torrent_id_returns_not_found_after_one_filtered_query() {
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let error = client
        .resolve_info_hash(&tref(MAGNET_A_HASH))
        .await
        .expect_err("missing torrent must not silently return the input hash");
    assert!(matches!(error, omni_clients::ClientError::NotFound(_)));
    let requests = server.requests();
    let queries: Vec<_> = requests
        .iter()
        .filter(|item| item.path == "/api/v2/torrents/info")
        .collect();
    assert_eq!(queries.len(), 1, "must issue exactly one filtered query");
    assert_eq!(
        queries[0].query_param("hashes").as_deref(),
        Some(MAGNET_A_HASH)
    );
}

#[tokio::test]
async fn qb_delete_carries_both_known_ids_without_preflight() {
    let v1 = "55".repeat(20);
    let v2 = "66".repeat(32);
    let truncated = v2[..40].to_owned();
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    client
        .delete(&TorrentRef::new(v1.clone(), Some(v2.clone())), true)
        .await
        .expect("delete");
    let requests = server.requests();
    assert!(
        !requests
            .iter()
            .any(|item| item.path == "/api/v2/torrents/info")
    );
    let delete = requests
        .iter()
        .find(|item| item.path == "/api/v2/torrents/delete")
        .expect("delete request");
    let form = form_map(&delete.body);
    assert_eq!(
        form.get("hashes").map(String::as_str),
        Some(format!("{v1}|{truncated}").as_str())
    );
}

#[tokio::test]
async fn qb_delete_legacy_v1_only_task_finds_and_removes_migrated_hybrid() {
    let v1 = "77".repeat(20);
    let v2 = "88".repeat(32);
    let truncated = v2[..40].to_owned();
    let mut existing = qb_torrent(&truncated, "Legacy.Hybrid", "/downloads", "", "");
    existing["infohash_v1"] = json!(v1);
    existing["infohash_v2"] = json!(v2);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![existing],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    client
        .delete(&TorrentRef::new(v1.clone(), None), true)
        .await
        .expect("legacy v1 delete must find and remove migrated hybrid");
    assert!(
        state.lock().expect("qb lock").torrents.is_empty(),
        "remote migrated hybrid must actually be deleted"
    );
}

#[tokio::test]
async fn transmission_maps_negative_two_ratio_to_infinite_and_negative_one_to_na() {
    let hash_b = "fedcba9876543210fedcba9876543210fedcba98";
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-ratio".to_owned(),
        torrents: vec![
            json!({
                "id": 1,
                "hashString": MAGNET_A_HASH,
                "name": "Infinite.Seed",
                "status": 6,
                "percentDone": 1.0,
                "rateDownload": 0,
                "rateUpload": 100,
                "eta": -1,
                "totalSize": 1024,
                "downloadedEver": 0,
                "downloadDir": "/downloads",
                "labels": [],
                "uploadRatio": -2.0,
                "secondsSeeding": 60,
                "peersSendingToUs": 0,
                "peersGettingFromUs": 1,
                "error": 0,
                "errorString": "",
                "files": [{"name": "a.mkv", "length": 1024, "bytesCompleted": 1024}],
                "fileStats": [{"bytesCompleted": 1024}]
            }),
            json!({
                "id": 2,
                "hashString": hash_b,
                "name": "Na.Torrent",
                "status": 4,
                "percentDone": 0.0,
                "rateDownload": 0,
                "rateUpload": 0,
                "eta": -1,
                "totalSize": 1024,
                "downloadedEver": 0,
                "downloadDir": "/downloads",
                "labels": [],
                "uploadRatio": -1.0,
                "secondsSeeding": 0,
                "peersSendingToUs": 0,
                "peersGettingFromUs": 0,
                "error": 0,
                "errorString": "",
                "files": [{"name": "b.mkv", "length": 1024, "bytesCompleted": 0}],
                "fileStats": [{"bytesCompleted": 0}]
            }),
        ],
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("driver");
    let list = client.list_torrents().await.expect("list");
    let inf = list
        .iter()
        .find(|t| t.info_hash == MAGNET_A_HASH)
        .expect("inf torrent");
    assert_eq!(inf.ratio, 0.0);
    assert!(inf.ratio_infinite);
    let na = list
        .iter()
        .find(|t| t.info_hash == hash_b)
        .expect("na torrent");
    assert_eq!(na.ratio, 0.0);
    assert!(!na.ratio_infinite);

    let details = client.list_torrent_details().await.expect("details");
    let inf_detail = details
        .iter()
        .find(|t| t.hash == MAGNET_A_HASH)
        .expect("inf detail");
    assert_eq!(inf_detail.ratio, 0.0);
    assert!(inf_detail.ratio_infinite);
    let na_detail = details
        .iter()
        .find(|t| t.hash == hash_b)
        .expect("na detail");
    assert_eq!(na_detail.ratio, 0.0);
    assert!(!na_detail.ratio_infinite);
}

#[tokio::test]
async fn qb_brand_new_btih_only_hybrid_migrating_before_post_add_lookup_is_not_duplicate() {
    // Red-Team 2.1: 新建 btih-only hybrid 在 POST /torrents/add 返回后、回查前迅速加载元数据并
    // 把 TorrentID 迁到截断 v2，必须返回 duplicate=false 和新 canonical hash。
    let v1 = "aa".repeat(20);
    let v2 = "bb".repeat(32);
    let truncated_v2 = v2[..40].to_owned();
    let added = Arc::new(Mutex::new(false));
    let v1_h = v1.clone();
    let v2_h = v2.clone();
    let trunc_h = truncated_v2.clone();
    let added_h = Arc::clone(&added);
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=fast-meta; Path=/")
        }
        "/api/v2/torrents/add" => {
            *added_h.lock().expect("added lock") = true;
            MockResponse::text(200, "Ok.")
        }
        "/api/v2/torrents/info" => {
            if !*added_h.lock().expect("added lock") {
                return MockResponse::json(200, json!([]));
            }
            let mut item = qb_torrent(&trunc_h, "Fast.Meta.Hybrid", "/downloads", "", "");
            item["infohash_v1"] = json!(v1_h);
            item["infohash_v2"] = json!(v2_h);
            item["has_metadata"] = json!(true);
            let list = match request.query_param("hashes") {
                Some(raw) if qb_value_matches_hashes(&item, &raw) => vec![item],
                Some(_) => Vec::new(),
                None => vec![item],
            };
            MockResponse::json(200, Value::Array(list))
        }
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(format!(
            "magnet:?xt=urn:btih:{v1}&dn=FastMeta"
        ))),
        ..AddTorrentRequest::default()
    };
    let outcome = client.add_torrent(&request).await.expect("fast-meta add");
    assert!(
        !outcome.duplicate,
        "brand-new hybrid migrating before post-add lookup must not be flagged duplicate"
    );
    assert_eq!(outcome.info_hash.as_deref(), Some(truncated_v2.as_str()));
    assert_eq!(outcome.info_hash_v1.as_deref(), Some(v1.as_str()));
    assert_eq!(outcome.info_hash_v2.as_deref(), Some(v2.as_str()));
    assert!(outcome.has_metadata);
}

#[tokio::test]
async fn qb_unverified_metadata_less_remote_hashes_never_enter_action_hashes() {
    // Red-Team 2.1: 远端伪造未加载元数据条目（has_metadata=false, state=metaDL）携带他人 TorrentID X
    // 作为 infohash_v1 时，delete/pause/update 绝不能把 X 拼进 hashes=。
    let attacker_h = "22".repeat(20);
    let victim_x = "33".repeat(20);
    let attacker_v2 = format!("{attacker_h}{}", "4".repeat(24));
    let mut forged = qb_torrent(&attacker_h, "Forged.MetaDL", "/downloads", "", "");
    forged["state"] = json!("metaDL");
    forged["size"] = json!(0);
    forged["total_size"] = json!(-1);
    forged["has_metadata"] = json!(false);
    forged["infohash_v1"] = json!(victim_x);
    forged["infohash_v2"] = json!(attacker_v2);
    let victim = qb_torrent(&victim_x, "Victim.Hybrid", "/downloads", "", "");
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![forged, victim],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let torrent = TorrentRef::new(attacker_h.clone(), None);
    client.pause(&torrent).await.expect("pause forged");
    client.delete(&torrent, true).await.expect("delete forged");
    let remaining = state.lock().expect("qb lock").torrents.clone();
    assert_eq!(remaining.len(), 1, "victim torrent must survive");
    assert_eq!(remaining[0]["hash"], json!(victim_x));
    for req in server.requests() {
        if matches!(
            req.path.as_str(),
            "/api/v2/torrents/pause" | "/api/v2/torrents/delete"
        ) {
            let form = form_map(&req.body);
            let hashes = form.get("hashes").map(String::as_str).unwrap_or("");
            assert!(
                !hashes.split('|').any(|id| id == victim_x),
                "action {} must never include unverified remote hash: {hashes}",
                req.path
            );
        }
    }
}

#[tokio::test]
async fn qb_update_clears_legacy_untrimmed_tags_via_remove_all_then_readds() {
    // Red-Team 3.4: 旧版含前导空格的脏标签 `"hd,  zh"` 无法按名 removeTags，
    // 需走空 tags（removeAllTags）再 addTags 目标集合。
    let mut item = qb_torrent(MAGNET_A_HASH, "Dirty.Tags", "/downloads", "", "hd,  zh");
    item["has_metadata"] = json!(true);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![item],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    client
        .update(
            &tref(MAGNET_A_HASH),
            &DownloaderTaskUpdate {
                tags: Some(vec![" hd ".to_owned()]),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect("update tags");
    let requests = server.requests();
    let remove = requests
        .iter()
        .find(|req| req.path == "/api/v2/torrents/removeTags")
        .expect("removeTags called");
    assert_eq!(
        form_map(&remove.body).get("tags").map(String::as_str),
        Some("")
    );
    let add = requests
        .iter()
        .find(|req| req.path == "/api/v2/torrents/addTags")
        .expect("addTags called");
    assert_eq!(
        form_map(&add.body).get("tags").map(String::as_str),
        Some("hd")
    );
}

#[tokio::test]
async fn qb_details_skips_meta_dl_fallback_and_caps_46_fallback_requests() {
    // Red-Team 3.6: metaDL/has_metadata=false 跳过 `/torrents/files`；4.6 超过 2000 回退 fail-closed。
    let meta_dl = json!({
        "hash": MAGNET_A_HASH,
        "name": "MetaDL.Item",
        "state": "metaDL",
        "progress": 0.0,
        "size": 0,
        "total_size": -1,
        "has_metadata": false,
        "save_path": "/downloads",
        "ratio": 0.0,
        "seeding_time": 0
    });
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![meta_dl],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http.clone(),
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let details = client.list_torrent_details().await.expect("metaDL details");
    assert_eq!(details.len(), 1);
    assert!(details[0].files.is_empty());
    assert!(
        !server
            .requests()
            .iter()
            .any(|req| req.path == "/api/v2/torrents/files"),
        "metaDL without files field must skip /torrents/files fallback"
    );

    // qB 4.6（无 files 字段）超过 2000 条直接 SnapshotLimit fail-closed，不发 2001 次 /files。
    let bulk: Vec<Value> = (0..2_001)
        .map(|i| qb_torrent(&format!("{:040x}", i + 1), "Legacy46", "/downloads", "", ""))
        .collect();
    let bulk_state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: bulk,
        ..QbState::default()
    }));
    let bulk_server = MockServer::start(qb_handler(bulk_state)).await;
    let bulk_client = DownloaderDriver::from_record(
        http,
        &record(
            DownloaderKind::Qbittorrent,
            &bulk_server.base_url(),
            QB_PASSWORD,
        ),
    )
    .expect("bulk driver");
    let err = bulk_client
        .list_torrent_details()
        .await
        .expect_err("over-budget 4.6 fallback must fail closed");
    assert!(
        matches!(err, omni_clients::ClientError::SnapshotLimit { .. }),
        "expected SnapshotLimit, got {err:?}"
    );
    assert!(
        !bulk_server
            .requests()
            .iter()
            .any(|req| req.path == "/api/v2/torrents/files"),
        "over-budget fallback must abort before issuing /torrents/files"
    );
}

#[tokio::test]
async fn qb_info_500_with_oversized_error_body_is_bounded() {
    // Red-Team 3.5: 160 MiB 的 info 路径遇到 500 超大错误体时，错误体按 64 KiB 上限截断读取。
    let oversized = "E".repeat(5 * 1024 * 1024);
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=err-cap; Path=/")
        }
        "/api/v2/torrents/info" => MockResponse::text(500, &oversized),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    let err = client
        .list_torrents()
        .await
        .expect_err("500 must return status error");
    assert!(matches!(
        err,
        omni_clients::ClientError::Status { status: 500, .. }
    ));
    assert!(
        err.to_string().contains("EEE"),
        "error prefix must be preserved instead of emptied on >64 KiB error body: {err}"
    );
}

#[tokio::test]
async fn qb_delete_64_char_key_does_not_delete_unrelated_v1_prefix_torrent() {
    // Red-Team 3.3: 64 位任务键在远端已不存在时，绝不能截成 40 位前缀误删占用了同前缀的无关 v1 种子。
    let victim_v1 = "99".repeat(20);
    let crafted_v2 = format!("{victim_v1}{}", "a".repeat(24));
    let mut victim = qb_torrent(&victim_v1, "Victim.NativeV1", "/downloads", "", "");
    victim["infohash_v1"] = json!(victim_v1);
    let state = Arc::new(Mutex::new(QbState {
        password: QB_PASSWORD.to_owned(),
        sid: "sid-1".to_owned(),
        torrents: vec![victim],
        ..QbState::default()
    }));
    let server = MockServer::start(qb_handler(Arc::clone(&state))).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");
    client
        .delete(&TorrentRef::new(crafted_v2, None), true)
        .await
        .expect("missing 64-char torrent delete is idempotent");
    assert_eq!(
        state.lock().expect("qb lock").torrents.len(),
        1,
        "unrelated native v1 torrent must survive"
    );
    assert!(
        !server
            .requests()
            .iter()
            .any(|req| req.path == "/api/v2/torrents/delete"),
        "must not POST /torrents/delete when full v2 hash does not match"
    );
}

#[tokio::test]
async fn qb_update_creates_missing_category_on_409_and_avoids_partial_writes() {
    let created_cats = Arc::new(Mutex::new(Vec::<String>::new()));
    let created_h = Arc::clone(&created_cats);
    let handler = move |request: &MockRequest| match request.path.as_str() {
        "/api/v2/auth/login" => {
            MockResponse::text(200, "Ok.").header("Set-Cookie", "SID=cat-sid; Path=/")
        }
        "/api/v2/torrents/info" => {
            let mut item = qb_torrent(MAGNET_A_HASH, "Cat.Test", "/downloads", "old", "");
            item["has_metadata"] = json!(true);
            MockResponse::json(200, json!([item]))
        }
        "/api/v2/torrents/setCategory" => {
            let cat = form_map(&request.body)
                .get("category")
                .cloned()
                .unwrap_or_default();
            if created_h.lock().expect("cat lock").contains(&cat) {
                MockResponse::text(200, "")
            } else {
                MockResponse::text(409, "Incorrect category name")
            }
        }
        "/api/v2/torrents/createCategory" => {
            let cat = form_map(&request.body)
                .get("category")
                .cloned()
                .unwrap_or_default();
            if cat.contains('/') {
                MockResponse::text(400, "Category name is invalid")
            } else {
                created_h.lock().expect("cat lock").push(cat);
                MockResponse::text(200, "")
            }
        }
        "/api/v2/torrents/setDownloadLimit" => MockResponse::text(200, ""),
        _ => MockResponse::text(404, "Not Found"),
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let client = DownloaderDriver::from_record(
        http,
        &record(DownloaderKind::Qbittorrent, &server.base_url(), QB_PASSWORD),
    )
    .expect("driver");

    // 1. 不存在的新分类：409 -> createCategory -> 重试 setCategory 成功，再写限速。
    client
        .update(
            &tref(MAGNET_A_HASH),
            &DownloaderTaskUpdate {
                category: Some("new-cat".to_owned()),
                download_limit: Some(1_048_576),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect("missing category should be created and retried");
    assert!(
        created_cats
            .lock()
            .expect("cat lock")
            .iter()
            .any(|c| c == "new-cat")
    );

    // 2. 非法分类名（createCategory 报 400）：绝不能先下发 setDownloadLimit 造成部分更新。
    let before_limits = server
        .requests()
        .iter()
        .filter(|req| req.path == "/api/v2/torrents/setDownloadLimit")
        .count();
    let err = client
        .update(
            &tref(MAGNET_A_HASH),
            &DownloaderTaskUpdate {
                category: Some("bad/cat".to_owned()),
                download_limit: Some(2_097_152),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect_err("invalid category must fail");
    assert!(matches!(
        err,
        omni_clients::ClientError::Status { status: 400, .. }
    ));
    let after_limits = server
        .requests()
        .iter()
        .filter(|req| req.path == "/api/v2/torrents/setDownloadLimit")
        .count();
    assert_eq!(
        before_limits, after_limits,
        "invalid category must fail before mutating download limit"
    );
}

fn tr_rpc_calls(server: &MockServer) -> Vec<(String, Value)> {
    server
        .requests()
        .into_iter()
        .filter_map(|request| {
            let payload: Value = serde_json::from_slice(&request.body).ok()?;
            let method = payload.get("method")?.as_str()?.to_owned();
            let arguments = payload.get("arguments").cloned().unwrap_or(Value::Null);
            Some((method, arguments))
        })
        .collect()
}

fn tr_ok(value: Value) -> MockResponse {
    MockResponse::json(200, json!({"result": "success", "arguments": value}))
}

fn tr_client(server: &MockServer) -> TransmissionClient {
    let http = HttpClient::new(8, 4).expect("http client");
    TransmissionClient::new(
        http,
        &record(
            DownloaderKind::Transmission,
            &server.base_url(),
            TR_PASSWORD,
        ),
    )
    .expect("transmission client")
}

#[tokio::test]
async fn transmission_add_writes_labels_ratio_and_limits_in_one_torrent_set() {
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec![" hd ".to_owned(), "hd".to_owned(), "pt".to_owned()],
        ratio_limit: Some(1.5),
        download_limit: Some(1024),
        upload_limit: Some(2048),
        ..AddTorrentRequest::default()
    };
    let outcome = client.add_torrent(&request).await.expect("add");
    assert!(!outcome.duplicate);

    let calls = tr_rpc_calls(&server);
    let adds: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "torrent-add")
        .collect();
    assert!(!adds.is_empty());
    for (_, arguments) in &adds {
        assert!(arguments.get("labels").is_none(), "{arguments}");
        assert!(arguments.get("seedRatioLimit").is_none(), "{arguments}");
        assert!(arguments.get("seedRatioMode").is_none(), "{arguments}");
    }
    let sets: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "torrent-set")
        .collect();
    assert_eq!(sets.len(), 1, "all optional settings must be merged");
    let arguments = &sets[0].1;
    assert_eq!(arguments["ids"], json!([MAGNET_A_HASH]));
    assert_eq!(arguments["labels"], json!(["hd", "pt"]));
    assert_eq!(arguments["seedRatioLimit"], json!(1.5));
    assert_eq!(arguments["seedRatioMode"], json!(1));
    assert_eq!(arguments["downloadLimited"], json!(true));
    assert_eq!(arguments["downloadLimit"], json!(1));
    assert_eq!(arguments["uploadLimited"], json!(true));
    assert_eq!(arguments["uploadLimit"], json!(2));

    let torrents = client.list_torrents().await.expect("list");
    let item = &torrents[0];
    assert_eq!(item.tags, vec!["hd".to_owned(), "pt".to_owned()]);
    assert_eq!(item.download_limit, Some(1000));
    assert_eq!(item.upload_limit, Some(2000));
    assert_eq!(item.ratio, 0.5);
    assert!(!item.download_limit_blocked);
    assert!(!item.upload_limit_blocked);
}

#[tokio::test]
async fn transmission_add_duplicate_skips_torrent_set_and_preserves_config() {
    let entry = json!({
        "id": 7,
        "hashString": MAGNET_A_HASH,
        "name": "Existing",
        "status": 4,
        "percentDone": 0.25,
        "downloadDir": "/downloads",
        "labels": ["keep"],
        "uploadRatio": 0.5,
        "seedRatioLimit": 3.0,
        "seedRatioMode": 1,
        "downloadLimited": true,
        "downloadLimit": 5,
        "uploadLimited": true,
        "uploadLimit": 7,
        "error": 0,
        "errorString": ""
    });
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        next_id: 7,
        torrents: vec![entry],
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["new".to_owned()],
        ratio_limit: Some(2.0),
        download_limit: Some(2048),
        upload_limit: Some(4096),
        ..AddTorrentRequest::default()
    };
    let outcome = client.add_torrent(&request).await.expect("duplicate");
    assert!(outcome.duplicate);
    let calls = tr_rpc_calls(&server);
    assert!(
        !calls.iter().any(|(method, _)| method == "torrent-set"),
        "duplicate must not overwrite labels/ratio/limits"
    );
    assert!(!calls.iter().any(|(method, _)| method == "torrent-remove"));
    let torrents = state.lock().expect("state").torrents.clone();
    let stored = &torrents[0];
    assert_eq!(stored["labels"], json!(["keep"]));
    assert_eq!(stored["seedRatioLimit"], json!(3.0));
    assert_eq!(stored["seedRatioMode"], json!(1));
    assert_eq!(stored["downloadLimited"], json!(true));
    assert_eq!(stored["downloadLimit"], json!(5));
    assert_eq!(stored["uploadLimited"], json!(true));
    assert_eq!(stored["uploadLimit"], json!(7));
    assert_eq!(stored["uploadRatio"], json!(0.5));
}

#[tokio::test]
async fn transmission_add_without_optional_settings_sends_no_torrent_set() {
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        ..AddTorrentRequest::default()
    };
    client.add_torrent(&request).await.expect("add");
    let calls = tr_rpc_calls(&server);
    assert!(!calls.iter().any(|(method, _)| method == "torrent-set"));
    assert_eq!(
        state.lock().expect("state").torrents[0]["labels"],
        json!([])
    );
}

#[tokio::test]
async fn transmission_add_uses_hash_ids_when_remote_id_missing() {
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = Arc::clone(&calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        captured.lock().expect("calls").push(payload.clone());
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"hashString": MAGNET_A_HASH, "name": "NoId"}
            })),
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    client.add_torrent(&request).await.expect("add without id");
    let calls = calls.lock().expect("calls").clone();
    let sets: Vec<_> = calls
        .iter()
        .filter(|payload| payload["method"] == json!("torrent-set"))
        .collect();
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0]["arguments"]["ids"], json!([MAGNET_A_HASH]));
    assert_eq!(sets[0]["arguments"]["labels"], json!(["pt"]));
}

#[tokio::test]
async fn transmission_add_rejects_invalid_tags_and_seeding_limit_before_rpc() {
    let server =
        MockServer::start(|_request: &MockRequest| MockResponse::text(500, "must not be called"))
            .await;
    let client = tr_client(&server);
    let base = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        ..AddTorrentRequest::default()
    };
    for tags in [
        vec!["bad,tag".to_owned()],
        vec![" ".to_owned()],
        vec!["ctrl\u{0007}".to_owned()],
    ] {
        let request = AddTorrentRequest {
            tags,
            ..base.clone()
        };
        let error = client.add_torrent(&request).await.expect_err("invalid tag");
        assert!(matches!(error, ClientError::Config(_)), "{error:?}");
    }
    let request = AddTorrentRequest {
        seeding_time_limit: Some(0),
        ..base.clone()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("seeding_time_limit");
    assert!(matches!(error, ClientError::Config(_)), "{error:?}");
    assert_eq!(server.request_count(), 0, "validation must precede any RPC");

    let update_error = client
        .update(
            MAGNET_A_HASH,
            &DownloaderTaskUpdate {
                seeding_time_limit: Some(0),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect_err("update seeding_time_limit");
    assert!(matches!(update_error, ClientError::Config(_)));
    let update_error = client
        .update(
            MAGNET_A_HASH,
            &DownloaderTaskUpdate {
                tags: Some(vec!["bad,tag".to_owned()]),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect_err("update tags");
    assert!(matches!(update_error, ClientError::Config(_)));
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn transmission_torrent_set_retries_once_on_503_and_succeeds() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let get_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let set_h = Arc::clone(&set_calls);
    let get_h = Arc::clone(&get_calls);
    let remove_h = Arc::clone(&remove_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "Retry"}
            })),
            "torrent-set" => {
                let call = set_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                if call == 0 {
                    MockResponse::text(503, "temporarily unavailable")
                } else {
                    tr_ok(json!({}))
                }
            }
            "torrent-get" => {
                get_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                assert_eq!(payload["arguments"]["fields"], json!(["id", "hashString"]));
                tr_ok(json!({"torrents": [{"id": 1, "hashString": MAGNET_A_HASH}]}))
            }
            "torrent-remove" => {
                remove_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    client.add_torrent(&request).await.expect("retry succeeds");
    assert_eq!(set_calls.load(Ordering::SeqCst), 2, "one retry only");
    assert_eq!(
        get_calls.load(Ordering::SeqCst),
        1,
        "retry success must verify target still exists"
    );
    assert_eq!(remove_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn transmission_torrent_set_timeout_retry_verifies_torrent_still_exists() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let get_calls = Arc::new(AtomicUsize::new(0));
    let set_h = Arc::clone(&set_calls);
    let get_h = Arc::clone(&get_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "Timeout"}
            })),
            "torrent-set" => {
                let call = set_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                if call == 0 {
                    tr_ok(json!({})).delay(Duration::from_millis(1200))
                } else {
                    tr_ok(json!({}))
                }
            }
            "torrent-get" => {
                get_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                assert_eq!(payload["arguments"]["fields"], json!(["id", "hashString"]));
                tr_ok(json!({"torrents": [{"id": 1, "hashString": MAGNET_A_HASH}]}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let mut rec = record(
        DownloaderKind::Transmission,
        &server.base_url(),
        TR_PASSWORD,
    );
    rec.timeout_secs = 1;
    let client = TransmissionClient::new(http, &rec).expect("client");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    client
        .add_torrent(&request)
        .await
        .expect("verified success");
    assert_eq!(set_calls.load(Ordering::SeqCst), 2);
    assert_eq!(get_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transmission_torrent_set_timeout_retry_detects_missing_torrent() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let get_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let set_h = Arc::clone(&set_calls);
    let get_h = Arc::clone(&get_calls);
    let remove_h = Arc::clone(&remove_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "Ghost"}
            })),
            "torrent-set" => {
                let call = set_h.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    tr_ok(json!({})).delay(Duration::from_millis(1200))
                } else {
                    tr_ok(json!({}))
                }
            }
            "torrent-get" => {
                get_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                assert_eq!(payload["arguments"]["fields"], json!(["id", "hashString"]));
                tr_ok(json!({"torrents": []}))
            }
            "torrent-remove" => {
                remove_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let mut rec = record(
        DownloaderKind::Transmission,
        &server.base_url(),
        TR_PASSWORD,
    );
    rec.timeout_secs = 1;
    let client = TransmissionClient::new(http, &rec).expect("client");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("ghost torrent must fail");
    assert!(matches!(error, ClientError::NotFound(_)), "{error:?}");
    assert_eq!(set_calls.load(Ordering::SeqCst), 2);
    assert_eq!(get_calls.load(Ordering::SeqCst), 1);
    assert_eq!(remove_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn transmission_torrent_set_retry_failure_returns_original_error_without_rollback() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let set_h = Arc::clone(&set_calls);
    let remove_h = Arc::clone(&remove_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "NoRollback"}
            })),
            "torrent-set" => {
                set_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                MockResponse::text(503, "temporarily unavailable")
            }
            "torrent-remove" => {
                remove_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    let error = client.add_torrent(&request).await.expect_err("set fails");
    match error {
        ClientError::Status { status, message } => {
            assert_eq!(status, 503);
            assert!(message.contains("temporarily unavailable"), "{message}");
            assert!(!message.contains("远端可能残留未配置种子"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(set_calls.load(Ordering::SeqCst), 2, "one retry only");
    assert_eq!(
        remove_calls.load(Ordering::SeqCst),
        0,
        "retry failure must never roll back the added torrent"
    );
}

#[tokio::test]
async fn transmission_torrent_set_verify_error_propagates_without_rollback() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let get_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let set_h = Arc::clone(&set_calls);
    let get_h = Arc::clone(&get_calls);
    let remove_h = Arc::clone(&remove_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "VerifyError"}
            })),
            "torrent-set" => {
                let call = set_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                if call == 0 {
                    MockResponse::text(503, "temporarily unavailable")
                } else {
                    tr_ok(json!({}))
                }
            }
            "torrent-get" => {
                get_h.fetch_add(1, Ordering::SeqCst);
                assert_eq!(payload["arguments"]["ids"], json!([MAGNET_A_HASH]));
                assert_eq!(payload["arguments"]["fields"], json!(["id", "hashString"]));
                MockResponse::text(500, "verify failed")
            }
            "torrent-remove" => {
                remove_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("verify fails");
    match error {
        ClientError::Status { status, message } => {
            assert_eq!(status, 500, "verify error must propagate unchanged");
            assert!(message.contains("verify failed"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(set_calls.load(Ordering::SeqCst), 2);
    assert_eq!(get_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        remove_calls.load(Ordering::SeqCst),
        0,
        "verify failure must never roll back the added torrent"
    );
}

#[tokio::test]
async fn transmission_torrent_set_auth_rejection_skips_retry_and_rollback() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let set_h = Arc::clone(&set_calls);
    let remove_h = Arc::clone(&remove_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => tr_ok(json!({
                "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "Auth"}
            })),
            "torrent-set" => {
                set_h.fetch_add(1, Ordering::SeqCst);
                MockResponse::text(401, "Unauthorized")
            }
            "torrent-remove" => {
                remove_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let rec = record(
        DownloaderKind::Transmission,
        &server.base_url(),
        TR_PASSWORD,
    );
    let controls = http.downloader_controls();
    let client = TransmissionClient::new(http, &rec).expect("client");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("auth rejected");
    match error {
        ClientError::AuthRejected(message) => {
            assert!(message.contains("401"), "{message}");
            assert!(!message.contains("远端可能残留未配置种子"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(set_calls.load(Ordering::SeqCst), 1, "no retry on auth");
    assert_eq!(
        remove_calls.load(Ordering::SeqCst),
        0,
        "no rollback on auth"
    );
    assert!(controls.state(&rec).credentials_rejected());
}

#[tokio::test]
async fn transmission_torrent_set_circuit_open_skips_retry_and_rollback() {
    let set_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let state_slot: Arc<Mutex<Option<Arc<omni_clients::DownloaderControlState>>>> =
        Arc::new(Mutex::new(None));
    let slot_h = Arc::clone(&state_slot);
    let set_h = Arc::clone(&set_calls);
    let remove_h = Arc::clone(&remove_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-add" => {
                let state = slot_h
                    .lock()
                    .expect("state slot")
                    .clone()
                    .expect("state installed");
                for _ in 0..5 {
                    if let Some(permit) = state.breaker.try_acquire() {
                        permit.record_failure();
                    }
                }
                tr_ok(json!({
                    "torrent-added": {"id": 1, "hashString": MAGNET_A_HASH, "name": "Circuit"}
                }))
            }
            "torrent-set" => {
                set_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            "torrent-remove" => {
                remove_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let http = HttpClient::new(8, 4).expect("http client");
    let rec = record(
        DownloaderKind::Transmission,
        &server.base_url(),
        TR_PASSWORD,
    );
    let state = http.downloader_controls().state(&rec);
    *state_slot.lock().expect("state slot") = Some(state);
    let client = TransmissionClient::new(http, &rec).expect("client");
    let request = AddTorrentRequest {
        source: Some(TorrentSource::Link(MAGNET_A.to_owned())),
        tags: vec!["pt".to_owned()],
        ..AddTorrentRequest::default()
    };
    let error = client
        .add_torrent(&request)
        .await
        .expect_err("circuit open");
    assert!(matches!(error, ClientError::CircuitOpen(_)), "{error:?}");
    assert_eq!(set_calls.load(Ordering::SeqCst), 0);
    assert_eq!(remove_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn transmission_limit_zero_maps_to_blocked_and_write_zero_disables_limit() {
    let mut state = TrState {
        session: "tr-session-1".to_owned(),
        next_id: 4,
        ..TrState::default()
    };
    let entry = |id: i64, hash: &str, dl_limited: bool, dl: i64, ul_limited: bool, ul: i64| {
        json!({
            "id": id,
            "hashString": hash,
            "name": format!("T{id}"),
            "status": 4,
            "percentDone": 0.5,
            "downloadDir": "/downloads",
            "labels": [],
            "uploadRatio": 0.5,
            "error": 0,
            "errorString": "",
            "downloadLimited": dl_limited,
            "downloadLimit": dl,
            "uploadLimited": ul_limited,
            "uploadLimit": ul
        })
    };
    let h1 = "11".repeat(20);
    let h2 = "22".repeat(20);
    let h3 = "33".repeat(20);
    let h4 = "44".repeat(20);
    state.torrents = vec![
        entry(1, &h1, true, 0, true, 0),
        entry(2, &h2, false, 0, false, 0),
        entry(3, &h3, true, -5, true, -1),
        entry(4, &h4, true, 512, true, 2048),
    ];
    let state = Arc::new(Mutex::new(state));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let client = tr_client(&server);
    let torrents = client.list_torrents().await.expect("list");
    let by_hash = |hash: &str| {
        torrents
            .iter()
            .find(|item| item.info_hash == hash)
            .expect("torrent")
    };
    let blocked = by_hash(&h1);
    assert_eq!(blocked.download_limit, None);
    assert!(blocked.download_limit_blocked);
    assert_eq!(blocked.upload_limit, None);
    assert!(blocked.upload_limit_blocked);
    let unlimited = by_hash(&h2);
    assert_eq!(unlimited.download_limit, None);
    assert!(!unlimited.download_limit_blocked);
    assert_eq!(unlimited.upload_limit, None);
    assert!(!unlimited.upload_limit_blocked);
    let negative = by_hash(&h3);
    assert_eq!(negative.download_limit, None);
    assert!(!negative.download_limit_blocked);
    assert_eq!(negative.upload_limit, None);
    assert!(!negative.upload_limit_blocked);
    let limited = by_hash(&h4);
    assert_eq!(limited.download_limit, Some(512_000));
    assert!(!limited.download_limit_blocked);
    assert_eq!(limited.upload_limit, Some(2_048_000));
    assert!(!limited.upload_limit_blocked);

    client
        .update(
            &h4,
            &DownloaderTaskUpdate {
                download_limit: Some(0),
                upload_limit: Some(0),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect("disable limits");
    let stored = state
        .lock()
        .expect("state")
        .torrents
        .iter()
        .find(|item| item["hashString"] == json!(h4))
        .cloned()
        .expect("stored");
    assert_eq!(stored["downloadLimited"], json!(false));
    assert_eq!(stored["uploadLimited"], json!(false));
}

#[tokio::test]
async fn transmission_control_and_update_use_targeted_ids_only() {
    let h1 = "11".repeat(20);
    let h2 = "22".repeat(20);
    let entry = |id: i64, hash: &str| {
        json!({
            "id": id,
            "hashString": hash,
            "name": format!("T{id}"),
            "status": 4,
            "percentDone": 0.5,
            "downloadDir": "/downloads",
            "labels": [],
            "uploadRatio": 0.5,
            "error": 0,
            "errorString": "",
            "downloadLimited": false,
            "downloadLimit": 0,
            "uploadLimited": false,
            "uploadLimit": 0
        })
    };
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        next_id: 2,
        torrents: vec![entry(1, &h1), entry(2, &h2)],
        ..TrState::default()
    }));
    let server = MockServer::start(tr_handler(Arc::clone(&state))).await;
    let client = tr_client(&server);
    client.pause(&h2).await.expect("pause");
    client.resume(&h2).await.expect("resume");
    client
        .update(
            &h2,
            &DownloaderTaskUpdate {
                download_limit: Some(2048),
                tags: Some(vec!["hd".to_owned()]),
                save_path: Some("/downloads/moved".to_owned()),
                ratio_limit: Some(2.0),
                ..DownloaderTaskUpdate::default()
            },
        )
        .await
        .expect("update");
    client.delete(&h2, false).await.expect("delete");
    let calls = tr_rpc_calls(&server);
    let gets: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == "torrent-get")
        .collect();
    assert!(!gets.is_empty());
    for (_, arguments) in &gets {
        assert_eq!(
            arguments.get("ids"),
            Some(&json!([h2])),
            "control/update must resolve with targeted ids: {arguments}"
        );
    }
    let actions: Vec<_> = calls
        .iter()
        .filter(|(method, _)| {
            matches!(
                method.as_str(),
                "torrent-stop"
                    | "torrent-start"
                    | "torrent-set"
                    | "torrent-set-location"
                    | "torrent-remove"
            )
        })
        .collect();
    assert!(!actions.is_empty());
    for (method, arguments) in &actions {
        assert_eq!(
            arguments.get("ids"),
            Some(&json!([h2])),
            "{method} must target normalized hash id: {arguments}"
        );
    }
    assert_eq!(state.lock().expect("state").torrents.len(), 1);

    let before = server.request_count();
    let missing_hash = "99".repeat(20);
    let error = client.pause(&missing_hash).await.expect_err("missing");
    assert!(matches!(error, ClientError::NotFound(_)), "{error:?}");
    let added = &server.requests()[before..];
    assert!(!added.is_empty());
    assert!(added.iter().all(|request| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        payload["method"] == json!("torrent-get")
            && payload["arguments"]["ids"] == json!([missing_hash])
    }));

    let before_invalid = server.request_count();
    let error = client.pause("not-a-hash").await.expect_err("invalid hash");
    assert!(matches!(error, ClientError::Config(_)), "{error:?}");
    assert_eq!(server.request_count(), before_invalid);
}

#[tokio::test]
async fn transmission_get_detail_never_falls_back_and_missing_torrents_is_invalid() {
    let request_count = Arc::new(AtomicUsize::new(0));
    let count_h = Arc::clone(&request_count);
    let handler = move |_request: &MockRequest| {
        count_h.fetch_add(1, Ordering::SeqCst);
        tr_ok(json!({}))
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let error = client
        .get_torrent_detail(MAGNET_A_HASH)
        .await
        .expect_err("missing torrents field");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        1,
        "no full-list fallback"
    );
    let error = client
        .list_torrents()
        .await
        .expect_err("missing torrents field");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
    let error = client
        .list_torrent_details()
        .await
        .expect_err("missing torrents field");
    assert!(matches!(error, ClientError::InvalidResponse(_)));
    let error = client
        .pause(MAGNET_A_HASH)
        .await
        .expect_err("resolve missing torrents field");
    assert!(matches!(error, ClientError::InvalidResponse(_)));

    let empty_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = Arc::clone(&empty_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        captured.lock().expect("calls").push(payload);
        tr_ok(json!({"torrents": []}))
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    assert!(
        client
            .get_torrent_detail(MAGNET_A_HASH)
            .await
            .expect("empty detail")
            .is_none()
    );
    let calls = empty_calls.lock().expect("calls").clone();
    assert_eq!(calls.len(), 1, "no fallback request after empty detail");
    assert_eq!(calls[0]["arguments"]["ids"], json!([MAGNET_A_HASH]));
    assert!(calls[0]["arguments"]["fields"].is_array());
}

#[tokio::test]
async fn transmission_list_torrents_accepts_large_response_over_4mib() {
    let name = "a".repeat(5 * 1024 * 1024);
    let handler = move |_request: &MockRequest| {
        tr_ok(json!({
            "torrents": [{"id": 1, "hashString": MAGNET_A_HASH, "name": name.clone()}]
        }))
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let torrents = client.list_torrents().await.expect("large list");
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].name.chars().count(), 512);
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn transmission_list_torrents_rejects_response_over_32mib() {
    let name = "a".repeat(33 * 1024 * 1024);
    let handler = move |_request: &MockRequest| {
        tr_ok(json!({
            "torrents": [{"id": 1, "hashString": MAGNET_A_HASH, "name": name.clone()}]
        }))
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let error = client.list_torrents().await.expect_err("oversized");
    match error {
        ClientError::ResponseTooLarge { limit } => {
            assert_eq!(limit, MAX_TORRENT_LIST_RESPONSE_BYTES);
            assert_eq!(limit, 32 * 1024 * 1024);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn transmission_second_409_redacts_new_session_id_from_body() {
    let count = Arc::new(AtomicUsize::new(0));
    let count_h = Arc::clone(&count);
    let handler = move |_request: &MockRequest| {
        let call = count_h.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            MockResponse::text(409, "409 Conflict tr-first-secret")
                .header("X-Transmission-Session-Id", "tr-first-secret")
        } else {
            MockResponse::text(409, "409 Conflict tr-second-secret")
                .header("X-Transmission-Session-Id", "tr-second-secret")
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let error = client.test_connection().await.expect_err("persistent 409");
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("tr-first-secret"), "{rendered}");
    assert!(!rendered.contains("tr-second-secret"), "{rendered}");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn transmission_ensure_torrent_exists_rejects_mismatched_hash_and_uses_hash_ids() {
    let other_hash = "fedcba9876543210fedcba9876543210fedcba98";
    let action_ids: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let mode = Arc::new(AtomicUsize::new(0));
    let action_ids_h = Arc::clone(&action_ids);
    let mode_h = Arc::clone(&mode);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-get" => {
                if mode_h.load(Ordering::SeqCst) == 0 {
                    tr_ok(json!({
                        "torrents": [{"id": 99, "hashString": other_hash}]
                    }))
                } else {
                    tr_ok(json!({
                        "torrents": [
                            {"id": 99, "hashString": other_hash},
                            {"id": 42, "hashString": MAGNET_A_HASH}
                        ]
                    }))
                }
            }
            "torrent-stop" | "torrent-start" | "torrent-set" | "torrent-remove" => {
                action_ids_h
                    .lock()
                    .expect("ids")
                    .push(payload["arguments"]["ids"].clone());
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);

    // 1. 仅返回不匹配 hash 时，一律报 NotFound 且不发出任何动作 RPC。
    assert!(matches!(
        client.pause(MAGNET_A_HASH).await,
        Err(ClientError::NotFound(_))
    ));
    assert!(matches!(
        client.resume(MAGNET_A_HASH).await,
        Err(ClientError::NotFound(_))
    ));
    assert!(matches!(
        client
            .update(
                MAGNET_A_HASH,
                &DownloaderTaskUpdate {
                    download_limit: Some(1024),
                    ..DownloaderTaskUpdate::default()
                }
            )
            .await,
        Err(ClientError::NotFound(_))
    ));
    assert!(matches!(
        client.delete(MAGNET_A_HASH, false).await,
        Err(ClientError::NotFound(_))
    ));
    assert!(action_ids.lock().expect("ids").is_empty());

    // 2. 多条记录中不匹配项在前时，必须命中精确 hash；动作 RPC 仍携带规范 hash，
    //    而不是响应里的数字 id（42 / 99）。
    mode.store(1, Ordering::SeqCst);
    client.pause(MAGNET_A_HASH).await.expect("exact match");
    assert_eq!(
        *action_ids.lock().expect("ids"),
        vec![json!([MAGNET_A_HASH])]
    );
}

#[tokio::test]
async fn transmission_ensure_torrent_exists_rejects_non_positive_id() {
    let returned_id = Arc::new(Mutex::new(0_i64));
    let action_calls = Arc::new(AtomicUsize::new(0));
    let returned_id_h = Arc::clone(&returned_id);
    let action_calls_h = Arc::clone(&action_calls);
    let handler = move |request: &MockRequest| {
        let payload: Value = serde_json::from_slice(&request.body).expect("rpc json");
        match payload["method"].as_str().unwrap_or("") {
            "torrent-get" => {
                let id = *returned_id_h.lock().expect("id");
                tr_ok(json!({
                    "torrents": [{"id": id, "hashString": MAGNET_A_HASH}]
                }))
            }
            "torrent-stop" | "torrent-start" | "torrent-set" | "torrent-remove" => {
                action_calls_h.fetch_add(1, Ordering::SeqCst);
                tr_ok(json!({}))
            }
            _ => tr_ok(json!({})),
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);

    for bad_id in [0_i64, -1_i64] {
        *returned_id.lock().expect("id") = bad_id;
        assert!(matches!(
            client.pause(MAGNET_A_HASH).await,
            Err(ClientError::InvalidResponse(_))
        ));
        assert!(matches!(
            client.delete(MAGNET_A_HASH, true).await,
            Err(ClientError::InvalidResponse(_))
        ));
    }
    assert_eq!(action_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn transmission_nonstandard_error_arguments_do_not_mask_result_or_leak_values() {
    let bodies = [
        json!({"result": "invalid argument", "arguments": []}),
        json!({"result": "invalid argument", "arguments": ["LEAKVALUE"]}),
        json!({"result": "success", "arguments": ["LEAKVALUE"]}),
    ];
    let index = Arc::new(AtomicUsize::new(0));
    let index_h = Arc::clone(&index);
    let handler = move |_request: &MockRequest| {
        let body = bodies[index_h.fetch_add(1, Ordering::SeqCst)].clone();
        MockResponse::json(200, body)
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);

    for _ in 0..2 {
        let error = client
            .list_torrents()
            .await
            .expect_err("non-standard error arguments must not mask RPC result");
        let rendered = format!("{error} {error:?}");
        assert!(
            rendered.contains("Transmission torrent-get failed: invalid argument"),
            "{rendered}"
        );
        assert!(!rendered.contains("invalid type"), "{rendered}");
        assert!(!rendered.contains("LEAKVALUE"), "{rendered}");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{error:?}"
        );
    }

    let error = client
        .list_torrents()
        .await
        .expect_err("malformed success arguments must fail with fixed label");
    match error {
        ClientError::InvalidResponse(message) => {
            assert_eq!(message, "Transmission returned invalid torrent list");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(index.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn transmission_409_selects_last_valid_session_id_from_multi_value_headers() {
    let overlong = "x".repeat(4097);
    let cases: Vec<(Vec<String>, &str)> = vec![
        (vec!["tr-old".to_owned(), "tr-new".to_owned()], "tr-new"),
        (vec!["tr-old, tr-new-comma".to_owned()], "tr-new-comma"),
        (
            vec!["tr-old".to_owned(), "tr-new".to_owned(), overlong],
            "tr-new",
        ),
        (vec!["tr-old, , tr-new".to_owned()], "tr-new"),
    ];
    for (headers, expected) in cases {
        let expected = expected.to_owned();
        let count = Arc::new(AtomicUsize::new(0));
        let count_h = Arc::clone(&count);
        let headers_h = headers.clone();
        let expected_h = expected.clone();
        let handler = move |request: &MockRequest| {
            if count_h.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut response = MockResponse::text(409, "409 Conflict");
                for value in &headers_h {
                    response = response.header("X-Transmission-Session-Id", value);
                }
                response
            } else {
                assert_eq!(
                    request
                        .headers
                        .get("x-transmission-session-id")
                        .map(String::as_str),
                    Some(expected_h.as_str())
                );
                tr_ok(json!({"version": "4.0.6"}))
            }
        };
        let server = MockServer::start(handler).await;
        let client = tr_client(&server);
        assert_eq!(
            client.test_connection().await.expect("handshake retries"),
            "4.0.6"
        );
        assert_eq!(server.request_count(), 2);
    }
}

#[tokio::test]
async fn transmission_second_409_redacts_all_multi_value_session_ids() {
    let count = Arc::new(AtomicUsize::new(0));
    let count_h = Arc::clone(&count);
    let handler = move |request: &MockRequest| {
        let call = count_h.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            MockResponse::text(409, "409 Conflict")
                .header("X-Transmission-Session-Id", "tr-old-zero")
                .header("X-Transmission-Session-Id", "tr-new-zero")
        } else {
            assert_eq!(
                request
                    .headers
                    .get("x-transmission-session-id")
                    .map(String::as_str),
                Some("tr-new-zero")
            );
            MockResponse::text(
                409,
                "409 Conflict tr-new-zero tr-old-one tr-old-two tr-new-two",
            )
            .header("X-Transmission-Session-Id", "tr-old-one")
            .header("X-Transmission-Session-Id", "tr-old-two, tr-new-two")
        }
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let error = client.test_connection().await.expect_err("persistent 409");
    let rendered = format!("{error} {error:?}");
    for secret in ["tr-new-zero", "tr-old-one", "tr-old-two", "tr-new-two"] {
        assert!(!rendered.contains(secret), "{secret} leaked: {rendered}");
    }
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn transmission_get_detail_redacts_session_id_rotated_by_409() {
    let count = Arc::new(AtomicUsize::new(0));
    let count_h = Arc::clone(&count);
    let handler = move |request: &MockRequest| {
        if count_h.fetch_add(1, Ordering::SeqCst) == 0 {
            return MockResponse::text(409, "409 Conflict")
                .header("X-Transmission-Session-Id", "tr-detail-new");
        }
        assert_eq!(
            request
                .headers
                .get("x-transmission-session-id")
                .map(String::as_str),
            Some("tr-detail-new")
        );
        tr_ok(json!({
            "torrents": [{
                "id": 1,
                "hashString": MAGNET_A_HASH,
                "name": "Detail tr-detail-new",
                "status": 4,
                "percentDone": 0.5,
                "totalSize": 100,
                "uploadRatio": 0.5,
                "secondsSeeding": 0,
                "downloadDir": "/downloads/tr-detail-new",
                "files": [],
                "fileStats": [],
                "error": 0
            }]
        }))
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    let detail = client
        .get_torrent_detail(MAGNET_A_HASH)
        .await
        .expect("detail")
        .expect("some detail");
    assert!(!detail.name.contains("tr-detail-new"), "{}", detail.name);
    assert!(
        !detail.save_path.contains("tr-detail-new"),
        "{}",
        detail.save_path
    );
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn transmission_control_survives_numeric_id_reorder_between_verify_and_action() {
    let h1 = "11".repeat(20);
    let h2 = "22".repeat(20);
    let entry = |id: i64, hash: &str| {
        json!({
            "id": id,
            "hashString": hash,
            "name": format!("T{id}"),
            "status": 4,
            "percentDone": 0.5,
            "downloadDir": "/downloads",
            "labels": [],
            "uploadRatio": 0.5,
            "error": 0,
            "errorString": "",
            "downloadLimited": false,
            "downloadLimit": 0,
            "uploadLimited": false,
            "uploadLimit": 0
        })
    };
    let state = Arc::new(Mutex::new(TrState {
        session: "tr-session-1".to_owned(),
        next_id: 2,
        torrents: vec![entry(1, &h1), entry(2, &h2)],
        ..TrState::default()
    }));
    let base = tr_handler(Arc::clone(&state));
    let swapped = Arc::new(AtomicUsize::new(0));
    let swapped_h = Arc::clone(&swapped);
    let state_h = Arc::clone(&state);
    let h1_h = h1.clone();
    let h2_h = h2.clone();
    let handler = move |request: &MockRequest| {
        let response = base(request);
        if response.status == 200 {
            let payload: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            if payload["method"] == json!("torrent-get")
                && swapped_h.fetch_add(1, Ordering::SeqCst) == 0
            {
                // 模拟 Transmission 重启后数字 id 重排：h2 的 id 从 2 变成 1，h1 变成 2。
                let mut inner = state_h.lock().expect("state");
                for item in &mut inner.torrents {
                    if item["hashString"].as_str() == Some(h1_h.as_str()) {
                        item["id"] = json!(2);
                    } else if item["hashString"].as_str() == Some(h2_h.as_str()) {
                        item["id"] = json!(1);
                    }
                }
            }
        }
        response
    };
    let server = MockServer::start(handler).await;
    let client = tr_client(&server);
    client.pause(&h2).await.expect("pause by hash");
    let torrents = state.lock().expect("state").torrents.clone();
    let h1_entry = torrents
        .iter()
        .find(|item| item["hashString"].as_str() == Some(h1.as_str()))
        .expect("h1");
    let h2_entry = torrents
        .iter()
        .find(|item| item["hashString"].as_str() == Some(h2.as_str()))
        .expect("h2");
    assert_eq!(h1_entry["status"], json!(4), "h1 must stay downloading");
    assert_eq!(h2_entry["status"], json!(0), "h2 must be paused");
    assert_eq!(swapped.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn downloader_3xx_final_response_stops_at_64k_prefix() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf).await;
        stream
            .write_all(
                b"HTTP/1.1 302 Found\r\nContent-Length: 5000000\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("headers");
        stream
            .write_all(&vec![b'E'; 64 * 1024])
            .await
            .expect("prefix body");
        stream.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_secs(3)).await;
    });
    let http = HttpClient::new(4, 2).expect("http client");
    let controls = omni_clients::DownloaderControlRegistry::new();
    let rec = record(
        DownloaderKind::Qbittorrent,
        &format!("http://{addr}"),
        QB_PASSWORD,
    );
    let state = controls.state(&rec);
    let url = url::Url::parse(&format!("http://{addr}/api/v2/torrents/info")).expect("url");
    let response = http
        .downloader_request(omni_clients::DownloaderHttpRequest {
            downloader_id: 1,
            control: &state,
            method: omni_clients::HttpMethod::Get,
            url: &url,
            headers: &[],
            body: None,
            timeout: Duration::from_secs(2),
            secrets: &[],
            bypass_breaker: true,
            max_response_bytes: Some(MAX_TORRENT_INFO_RESPONSE_BYTES),
        })
        .await
        .expect("3xx must return within the prefix cap");
    assert_eq!(response.status, 302);
    assert_eq!(
        response.body.len(),
        64 * 1024,
        "3xx final response must stop at the 64 KiB prefix cap"
    );
    server.abort();
}
