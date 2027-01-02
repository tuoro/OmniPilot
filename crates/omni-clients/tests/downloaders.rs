//! Mock qBittorrent WebUI v2 / Transmission JSON-RPC 全链路测试。

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use omni_clients::{
    AddTorrentRequest, DownloaderDriver, DownloaderTaskUpdate, HttpClient, MAX_RESPONSE_BYTES,
    MAX_TORRENT_INFO_RESPONSE_BYTES, TorrentRef, TorrentSource, parse_magnet_infohash,
    parse_magnet_infohashes, parse_torrent,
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
                    "labels": arguments.get("labels").cloned().unwrap_or(json!([])),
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
            "torrent-get" => success(json!({"torrents": state.torrents.clone()})),
            "torrent-stop" | "torrent-start" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let status = if method == "torrent-stop" { 0 } else { 4 };
                for item in &mut state.torrents {
                    if ids.contains(&item["id"]) {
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
                state.torrents.retain(|item| !ids.contains(&item["id"]));
                success(json!({}))
            }
            "torrent-set" => {
                let ids = arguments
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for item in &mut state.torrents {
                    if !ids.contains(&item["id"]) {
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
                        item["uploadRatio"] = json!(ratio);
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
                    if ids.contains(&item["id"]) {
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
    assert_eq!(show.ratio, 2.0);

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
