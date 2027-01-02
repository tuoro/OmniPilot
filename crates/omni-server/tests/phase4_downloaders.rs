//! Phase 4 下载器管理、权限边界、SSRF 防线与 P0 端到端闭环集成测试。

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{Auth, HttpResponse, TestApp, spawn_router};
use omni_clients::{ClientError, HttpClient, parse_magnet_infohash, parse_torrent};
use omni_core::MediaType;
use omni_storage::{DownloadStatus, NewDownloadTask};
use serde_json::{Value, json};
use tokio::sync::Notify;

const QB_PASSWORD: &str = "{{SECRET_8n4pe5mg}}";
const TR_PASSWORD: &str = "{{SECRET_qm6v2d6s}}";
const ALICE_PASSWORD: &str = "alice-pass-123";
const BOB_PASSWORD: &str = "{{SECRET_j7b4s2ce}}";

fn torrent_bytes(name: &str) -> Vec<u8> {
    let mut info = Vec::new();
    info.extend_from_slice(b"d6:lengthi2048e4:name");
    info.extend_from_slice(format!("{}:", name.len()).as_bytes());
    info.extend_from_slice(name.as_bytes());
    info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
    info.extend_from_slice(&[9_u8; 20]);
    info.push(b'e');
    let mut torrent = Vec::new();
    torrent.extend_from_slice(b"d8:announce23:http://tracker.example/4:info");
    torrent.extend_from_slice(&info);
    torrent.push(b'e');
    torrent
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

fn form_map(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

// ---------------------------------------------------------------------------
// Mock qBittorrent WebUI API v2
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct QbMock {
    inner: Arc<Mutex<QbInner>>,
}

struct QbInner {
    password: String,
    sid: String,
    logins: usize,
    torrents: Vec<Value>,
    last_delete_files: Option<String>,
    always_ok_add: bool,
    truncate_v2_hash: bool,
    add_requests: usize,
    pause_started: Option<Arc<Notify>>,
    pause_release: Option<Arc<Notify>>,
}

impl QbMock {
    fn new(password: &str) -> Self {
        Self {
            inner: Arc::new(Mutex::new(QbInner {
                password: password.to_owned(),
                sid: "qb-sid".to_owned(),
                logins: 0,
                torrents: Vec::new(),
                last_delete_files: None,
                always_ok_add: false,
                truncate_v2_hash: false,
                add_requests: 0,
                pause_started: None,
                pause_release: None,
            })),
        }
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let inner = self.inner.lock().expect("qb lock");
        headers
            .get(COOKIE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == format!("SID={}", inner.sid))
    }

    fn torrents(&self) -> Vec<Value> {
        self.inner.lock().expect("qb lock").torrents.clone()
    }

    fn logins(&self) -> usize {
        self.inner.lock().expect("qb lock").logins
    }

    fn last_delete_files(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("qb lock")
            .last_delete_files
            .clone()
    }

    fn add_requests(&self) -> usize {
        self.inner.lock().expect("qb lock").add_requests
    }
}

fn qb_torrent(
    hash: &str,
    name: &str,
    save_path: &str,
    category: &str,
    tags: &str,
    state: &str,
) -> Value {
    json!({
        "hash": hash,
        "name": name,
        "state": state,
        "progress": 0.25,
        "dlspeed": 1000,
        "upspeed": 200,
        "eta": 60,
        "size": 2048,
        "total_size": 2048,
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

fn qb_router(mock: QbMock) -> Router {
    Router::new()
        .route("/api/v2_placeholder", get(|| async { "ok" }))
        .route("/api/v2/auth/login", post(qb_login))
        .route("/api/v2/app/version", get(qb_version))
        .route("/api/v2/torrents/add", post(qb_add))
        .route("/api/v2/torrents/info", get(qb_info))
        .route("/api/v2/torrents/pause", post(qb_action))
        .route("/api/v2/torrents/stop", post(qb_action))
        .route("/api/v2/torrents/resume", post(qb_action))
        .route("/api/v2/torrents/start", post(qb_action))
        .route("/api/v2/torrents/delete", post(qb_action))
        .route("/api/v2/torrents/setDownloadLimit", post(qb_action))
        .route("/api/v2/torrents/setUploadLimit", post(qb_action))
        .route("/api/v2/torrents/setCategory", post(qb_action))
        .route("/api/v2/torrents/addTags", post(qb_action))
        .route("/api/v2/torrents/removeTags", post(qb_action))
        .route("/api/v2/torrents/setLocation", post(qb_action))
        .route("/api/v2/torrents/setShareLimits", post(qb_action))
        .with_state(mock)
}

async fn qb_login(State(mock): State<QbMock>, body: Bytes) -> Response {
    let form = form_map(&body);
    let mut inner = mock.inner.lock().expect("qb lock");
    let ok = form.get("username").map(String::as_str) == Some("admin")
        && form.get("password").map(String::as_str) == Some(inner.password.as_str());
    if !ok {
        return (StatusCode::FORBIDDEN, "Fails.").into_response();
    }
    inner.logins += 1;
    let cookie = format!("SID={}; HttpOnly; Path=/", inner.sid);
    let mut headers = HeaderMap::new();
    headers.insert(
        SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("valid cookie header"),
    );
    (StatusCode::OK, headers, "Ok.").into_response()
}

async fn qb_version(State(mock): State<QbMock>, headers: HeaderMap) -> Response {
    if !mock.authorized(&headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    (StatusCode::OK, "v4.6.0").into_response()
}

async fn qb_add(State(mock): State<QbMock>, headers: HeaderMap, body: Bytes) -> Response {
    if !mock.authorized(&headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    mock.inner.lock().expect("qb lock").add_requests += 1;
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let (mut hash, name, save_path, category, tags) =
        if content_type.starts_with("multipart/form-data") {
            let file = multipart_field(&body, "torrents").expect("torrent part");
            let meta = parse_torrent(&file).expect("valid torrent");
            let save = multipart_field(&body, "savepath")
                .map(|value| String::from_utf8_lossy(&value).into_owned())
                .unwrap_or_else(|| "/downloads".to_owned());
            let category = multipart_field(&body, "category")
                .map(|value| String::from_utf8_lossy(&value).into_owned())
                .unwrap_or_default();
            let tags = multipart_field(&body, "tags")
                .map(|value| String::from_utf8_lossy(&value).into_owned())
                .unwrap_or_default();
            (meta.info_hash, meta.name, save, category, tags)
        } else {
            let form = form_map(&body);
            let link = form.get("urls").cloned().unwrap_or_default();
            let hash = parse_magnet_infohash(&link).expect("magnet hash");
            (
                hash,
                "Magnet Title".to_owned(),
                form.get("savepath")
                    .cloned()
                    .unwrap_or_else(|| "/downloads".to_owned()),
                form.get("category").cloned().unwrap_or_default(),
                form.get("tags").cloned().unwrap_or_default(),
            )
        };
    let mut inner = mock.inner.lock().expect("qb lock");
    let mut stored_v2 = None;
    if inner.truncate_v2_hash && hash.len() == 64 {
        stored_v2 = Some(hash.clone());
        hash = hash[..40].to_owned();
    }
    if inner
        .torrents
        .iter()
        .any(|item| item["hash"].as_str() == Some(hash.as_str()))
    {
        if inner.always_ok_add {
            return (StatusCode::OK, "Ok.").into_response();
        }
        return (StatusCode::OK, "Fails.").into_response();
    }
    let mut stored = qb_torrent(&hash, &name, &save_path, &category, &tags, "downloading");
    if let Some(v2) = stored_v2 {
        stored["infohash_v2"] = json!(v2);
    }
    inner.torrents.push(stored);
    (StatusCode::OK, "Ok.").into_response()
}

fn qb_value_matches_hashes(item: &Value, raw: &str) -> bool {
    let wanted: Vec<String> = raw
        .split('|')
        .map(|hash| hash.trim().to_ascii_lowercase())
        .filter(|hash| !hash.is_empty())
        .collect();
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
}

async fn qb_info(State(mock): State<QbMock>, headers: HeaderMap, uri: Uri) -> Response {
    if !mock.authorized(&headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let torrents = mock.torrents();
    let hashes = uri.query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "hashes")
            .map(|(_, value)| value.into_owned())
    });
    let torrents = match hashes {
        Some(raw) => torrents
            .into_iter()
            .filter(|item| qb_value_matches_hashes(item, &raw))
            .collect(),
        None => torrents,
    };
    (StatusCode::OK, Json(Value::Array(torrents))).into_response()
}

async fn qb_action(
    State(mock): State<QbMock>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !mock.authorized(&headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let form = form_map(&body);
    let hashes = form.get("hashes").cloned().unwrap_or_default();
    let path = uri.path();
    if path.ends_with("/pause") {
        let (started, release) = {
            let inner = mock.inner.lock().expect("qb lock");
            (inner.pause_started.clone(), inner.pause_release.clone())
        };
        if let (Some(started), Some(release)) = (started, release) {
            started.notify_one();
            release.notified().await;
        }
    }
    let mut inner = mock.inner.lock().expect("qb lock");
    if path.ends_with("/delete") {
        inner.last_delete_files = form.get("deleteFiles").cloned();
        inner
            .torrents
            .retain(|item| !qb_value_matches_hashes(item, &hashes));
        return (StatusCode::OK, "").into_response();
    }
    for item in &mut inner.torrents {
        if !qb_value_matches_hashes(item, &hashes) {
            continue;
        }
        if path.ends_with("/pause") || path.ends_with("/stop") {
            item["state"] = json!("pausedDL");
        } else if path.ends_with("/resume") || path.ends_with("/start") {
            item["state"] = json!("downloading");
        } else if path.ends_with("/setDownloadLimit") {
            item["dl_limit"] = json!(
                form.get("limit")
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(-1)
            );
        } else if path.ends_with("/setUploadLimit") {
            item["up_limit"] = json!(
                form.get("limit")
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(-1)
            );
        } else if path.ends_with("/setCategory") {
            item["category"] = json!(form.get("category").cloned().unwrap_or_default());
        } else if path.ends_with("/addTags") {
            let new_tags = form.get("tags").cloned().unwrap_or_default();
            let existing = item["tags"].as_str().unwrap_or("").to_owned();
            let combined = if existing.is_empty() {
                new_tags
            } else {
                format!("{existing},{new_tags}")
            };
            item["tags"] = json!(combined);
        } else if path.ends_with("/removeTags") {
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
        } else if path.ends_with("/setLocation") {
            item["save_path"] = json!(form.get("location").cloned().unwrap_or_default());
        } else if path.ends_with("/setShareLimits") {
            item["ratio"] = json!(
                form.get("ratioLimit")
                    .and_then(|value| value.parse::<f64>().ok())
                    .unwrap_or(0.5)
            );
        }
    }
    (StatusCode::OK, "").into_response()
}

// ---------------------------------------------------------------------------
// Mock Transmission JSON-RPC
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TrMock {
    inner: Arc<Mutex<TrInner>>,
}

struct TrInner {
    session: String,
    next_id: i64,
    torrents: Vec<Value>,
    last_delete_local: Option<bool>,
    canonical_v2_hash: Option<String>,
    calls: Vec<Value>,
}

impl TrMock {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TrInner {
                session: "tr-session".to_owned(),
                next_id: 0,
                torrents: Vec::new(),
                last_delete_local: None,
                canonical_v2_hash: None,
                calls: Vec::new(),
            })),
        }
    }

    fn torrents(&self) -> Vec<Value> {
        self.inner.lock().expect("tr lock").torrents.clone()
    }

    fn last_delete_local(&self) -> Option<bool> {
        self.inner.lock().expect("tr lock").last_delete_local
    }

    fn calls(&self) -> Vec<Value> {
        self.inner.lock().expect("tr lock").calls.clone()
    }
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

fn tr_router(mock: TrMock) -> Router {
    Router::new()
        .route("/transmission/rpc", post(tr_rpc))
        .with_state(mock)
}

async fn tr_rpc(State(mock): State<TrMock>, headers: HeaderMap, body: Bytes) -> Response {
    let expected_auth = format!("Basic {}", STANDARD.encode(format!("admin:{TR_PASSWORD}")));
    if headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        != Some(expected_auth.as_str())
    {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let mut inner = mock.inner.lock().expect("tr lock");
    let session_ok = headers
        .get("x-transmission-session-id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == inner.session);
    if !session_ok {
        let mut response_headers = HeaderMap::new();
        response_headers.insert(
            "x-transmission-session-id",
            HeaderValue::from_str(&inner.session).expect("session header"),
        );
        return (StatusCode::CONFLICT, response_headers, "409: Conflict").into_response();
    }
    let payload: Value = serde_json::from_slice(&body).expect("rpc json");
    let method = payload["method"].as_str().unwrap_or("");
    let arguments = payload.get("arguments").cloned().unwrap_or(Value::Null);
    inner
        .calls
        .push(json!({"method": method, "arguments": arguments.clone()}));
    let success = |value: Value| {
        (
            StatusCode::OK,
            Json(json!({"result": "success", "arguments": value})),
        )
            .into_response()
    };
    match method {
        "session-get" => success(json!({"version": "4.0.6"})),
        "torrent-add" => {
            let (mut hash, name) =
                if let Some(metainfo) = arguments.get("metainfo").and_then(Value::as_str) {
                    let bytes = STANDARD.decode(metainfo).expect("metainfo base64");
                    let meta = parse_torrent(&bytes).expect("metainfo torrent");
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
            if hash.len() == 64 {
                if let Some(canonical) = inner.canonical_v2_hash.clone() {
                    hash = canonical;
                }
            }
            if let Some(existing) = inner
                .torrents
                .iter()
                .find(|item| item["hashString"].as_str() == Some(hash.as_str()))
            {
                return success(json!({"torrent-duplicate": existing}));
            }
            inner.next_id += 1;
            let id = inner.next_id;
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
                "totalSize": 2048,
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
            inner.torrents.push(entry.clone());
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
            let torrents: Vec<Value> = inner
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
            for item in &mut inner.torrents {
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
            inner.last_delete_local = arguments.get("delete-local-data").and_then(Value::as_bool);
            inner.torrents.retain(|item| !tr_matches_ids(item, &ids));
            success(json!({}))
        }
        "torrent-set" => {
            let ids = arguments
                .get("ids")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in &mut inner.torrents {
                if !tr_matches_ids(item, &ids) {
                    continue;
                }
                if let Some(limited) = arguments.get("downloadLimited").and_then(Value::as_bool) {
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
            for item in &mut inner.torrents {
                if tr_matches_ids(item, &ids) {
                    item["downloadDir"] = location.clone();
                }
            }
            success(json!({}))
        }
        _ => success(json!({})),
    }
}

// ---------------------------------------------------------------------------
// Mock TMDB / PT site / internal target
// ---------------------------------------------------------------------------

fn movie_550() -> Value {
    json!({
        "id": 550,
        "title": "Fight Club",
        "original_title": "Fight Club",
        "release_date": "1999-10-15",
        "overview": "A ticking-time-bomb insomniac...",
        "poster_path": "/poster.jpg",
        "backdrop_path": "/backdrop.jpg",
        "vote_average": 8.433,
        "runtime": 139,
        "status": "Released",
        "tagline": "Mischief. Mayhem. Soap.",
        "genres": [{"id": 18, "name": "Drama"}],
        "imdb_id": "tt0137523"
    })
}

fn tmdb_router() -> Router {
    Router::new()
        .route(
            "/search/movie",
            get(|| async {
                Json(json!({"page": 1, "total_pages": 1, "total_results": 1, "results": [movie_550()]}))
            }),
        )
        .route(
            "/search/tv",
            get(|| async { Json(json!({"page": 1, "total_pages": 1, "total_results": 0, "results": []})) }),
        )
        .route(
            "/search/multi",
            get(|| async { Json(json!({"page": 1, "total_pages": 1, "total_results": 0, "results": []})) }),
        )
        .route("/movie/550", get(|| async { Json(movie_550()) }))
        .route(
            "/tv/1396",
            get(|| async { Json(json!({"id": 1396, "name": "Breaking Bad"})) }),
        )
        .route(
            "/tv/1396/season/1",
            get(|| async { Json(json!({"id": 1, "season_number": 1, "episodes": []})) }),
        )
}

#[derive(Clone)]
struct PtMock {
    hits: Arc<AtomicUsize>,
}

fn pt_router(pt: PtMock) -> Router {
    Router::new()
        .route("/", get(|| async { "<html><body>Mock PT</body></html>" }))
        .route(
            "/api/torrents",
            get(|| async {
                Json(json!({
                    "data": [
                        {
                            "attributes": {
                                "name": "Fight Club 1999 1080p BluRay x264",
                                "description": "Mock release 1080p",
                                "download_link": "/dl/1.torrent",
                                "details_link": "/details/1",
                                "size": 2_147_483_648u64,
                                "seeders": 42,
                                "leechers": 3,
                                "completed": 7,
                                "created_at": "2024-05-01 12:00:00"
                            }
                        },
                        {
                            "attributes": {
                                "name": "Fight Club 1999 2160p WEB-DL HDR",
                                "description": "Mock release 2160p",
                                "download_link": "/dl/2.torrent",
                                "details_link": "/details/2",
                                "size": 4_294_967_296u64,
                                "seeders": 60,
                                "leechers": 5,
                                "completed": 9,
                                "created_at": "2024-05-02 12:00:00"
                            }
                        }
                    ]
                }))
            }),
        )
        .route(
            "/dl/{file}",
            get(
                move |State(pt): State<PtMock>,
                      axum::extract::Path(file): axum::extract::Path<String>,
                      headers: HeaderMap| async move {
                    let cookie_ok = headers
                        .get(COOKIE)
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|value| value.contains("session=pt-secret"));
                    if !cookie_ok {
                        return (StatusCode::FORBIDDEN, "bad cookie").into_response();
                    }
                    pt.hits.fetch_add(1, Ordering::SeqCst);
                    let bytes = if file == "2.torrent" {
                        torrent_bytes("Fight Club 1999 2160p WEB-DL HDR")
                    } else {
                        torrent_bytes("Fight Club 1999 1080p BluRay x264")
                    };
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "application/x-bittorrent")],
                        bytes,
                    )
                        .into_response()
                },
            ),
        )
        .with_state(pt)
}

#[derive(Clone)]
struct InternalMock {
    hits: Arc<AtomicUsize>,
}

fn internal_router() -> (Router, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let state = InternalMock {
        hits: Arc::clone(&hits),
    };
    let router = Router::new()
        .route(
            "/secret.torrent",
            get(move |State(state): State<InternalMock>| async move {
                state.hits.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/x-bittorrent")],
                    torrent_bytes("Internal.Secret.2024"),
                )
                    .into_response()
            }),
        )
        .with_state(state);
    (router, hits)
}

#[derive(Clone)]
struct TorrentBytesMock {
    bytes: Arc<Vec<u8>>,
}

fn v2_torrent_router(bytes: Vec<u8>) -> Router {
    Router::new()
        .route(
            "/v2.torrent",
            get(|State(state): State<TorrentBytesMock>| async move {
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/x-bittorrent")],
                    (*state.bytes).clone(),
                )
                    .into_response()
            }),
        )
        .with_state(TorrentBytesMock {
            bytes: Arc::new(bytes),
        })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn put_setting(app: &TestApp, token: &str, key: &str, value: Value) {
    let response = app
        .request(
            Method::PUT,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(token),
            Some(&value),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::NO_CONTENT,
        "setting {key}: {}",
        response.text()
    );
}

async fn create_user(app: &TestApp, admin_token: &str, name: &str, password: &str) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(admin_token),
            Some(&json!({"name": name, "password": password})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("user id")
}

async fn create_site(
    app: &TestApp,
    token: &str,
    name: &str,
    addr: SocketAddr,
    cookie: Option<&str>,
    is_active: bool,
) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(token),
            Some(&json!({
                "name": name,
                "domain": format!("{name}.example"),
                "url": format!("http://{addr}/"),
                "timeout": 5,
                "cookie": cookie,
                "is_active": is_active,
                "note": {"schema": "json", "search_path": "/api/torrents"},
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("site id")
}

#[allow(clippy::too_many_arguments)]
async fn create_downloader(
    app: &TestApp,
    token: &str,
    name: &str,
    kind: &str,
    base_url: &str,
    password: &str,
    is_default: bool,
    is_active: bool,
) -> HttpResponse {
    app.request(
        Method::POST,
        "/api/v1/downloaders",
        Auth::Bearer(token),
        Some(&json!({
            "name": name,
            "kind": kind,
            "base_url": base_url,
            "username": "admin",
            "password": password,
            "is_default": is_default,
            "is_active": is_active,
            "timeout_secs": 3,
        })),
    )
    .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn downloader_management_crud_redaction_validation_and_roles() {
    let app = TestApp::new("p4-downloader-crud").await;
    let (admin, _) = app.bootstrap_admin("p4-downloader-crud").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let base = format!("http://{qb_addr}");

    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &base,
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created_body = created.json();
    let qb_id = created_body["id"].as_i64().expect("id");
    assert_eq!(created_body["password"], "[REDACTED]");
    assert_eq!(created_body["kind"], "qbittorrent");
    assert_eq!(created_body["is_default"], true);
    assert_eq!(created_body["default_tags"], json!([]));
    assert!(!created.text().contains(QB_PASSWORD));
    let stored = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("db read")
        .expect("record");
    assert_eq!(stored.password.as_deref(), Some(QB_PASSWORD));

    let fetched = app
        .request(
            Method::GET,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(fetched.status, StatusCode::OK);
    assert_eq!(fetched.json()["password"], "[REDACTED]");
    assert!(!fetched.text().contains(QB_PASSWORD));

    let listed = app
        .request(
            Method::GET,
            "/api/v1/downloaders?page=1&page_size=10",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    let listed = listed.json();
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["page"], 1);
    assert_eq!(listed["page_size"], 10);
    assert_eq!(listed["items"][0]["password"], "[REDACTED]");

    let tested = app
        .request(
            Method::POST,
            &format!("/api/v1/downloaders/{qb_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tested.status, StatusCode::OK, "{}", tested.text());
    let tested = tested.json();
    assert_eq!(tested["ok"], true);
    assert_eq!(tested["kind"], "qbittorrent");
    assert_eq!(tested["version"], "v4.6.0");
    assert!(tested["elapsed_ms"].is_number());
    assert_eq!(qb.logins(), 1);

    // 省略密码 + [REDACTED] 均保留旧密码；任意 PATCH 驱逐会话缓存。
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "qb-main-renamed", "default_tags": ["pt", "4k"]})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    assert_eq!(patched.json()["default_tags"], json!(["pt", "4k"]));
    let stored = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("db read")
        .expect("record");
    assert_eq!(stored.password.as_deref(), Some(QB_PASSWORD));
    let tested = app
        .request(
            Method::POST,
            &format!("/api/v1/downloaders/{qb_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tested.json()["ok"], true);
    assert_eq!(qb.logins(), 2, "patch evicts session cache");

    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"password": "[REDACTED]"})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK);
    let stored = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("db read")
        .expect("record");
    assert_eq!(stored.password.as_deref(), Some(QB_PASSWORD));

    let cleared = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"password": null})),
        )
        .await;
    assert_eq!(cleared.status, StatusCode::OK, "{}", cleared.text());
    assert_eq!(cleared.json()["password"], Value::Null);
    let stored = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("db read")
        .expect("record");
    assert_eq!(stored.password, None);
    let failed = app
        .request(
            Method::POST,
            &format!("/api/v1/downloaders/{qb_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(failed.status, StatusCode::OK);
    assert_eq!(failed.json()["ok"], false);
    assert_eq!(failed.json()["version"], Value::Null);

    let restored = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"password": QB_PASSWORD})),
        )
        .await;
    assert_eq!(restored.status, StatusCode::OK);
    let ok_again = app
        .request(
            Method::POST,
            &format!("/api/v1/downloaders/{qb_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(ok_again.json()["ok"], true);

    // 全局唯一默认下载器。
    let second = create_downloader(
        &app,
        &admin.access_token,
        "qb-second",
        "qbittorrent",
        &base,
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(second.status, StatusCode::CREATED);
    let second_id = second.json()["id"].as_i64().expect("id");
    let first = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("db")
        .expect("record");
    assert!(!first.is_default);
    let second_record = app
        .state
        .downloaders
        .get_by_id(second_id)
        .await
        .expect("db")
        .expect("record");
    assert!(second_record.is_default);
    let switch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_default": true})),
        )
        .await;
    assert_eq!(switch.status, StatusCode::OK);
    assert!(
        !app.state
            .downloaders
            .get_by_id(second_id)
            .await
            .expect("db")
            .expect("record")
            .is_default
    );

    // 校验边界。
    for invalid in [
        json!({"name": "bad", "kind": "qbittorrent", "base_url": "http://user:pass@127.0.0.1:1"}),
        json!({"name": "bad", "kind": "qbittorrent", "base_url": "http://127.0.0.1:1?token=x"}),
        json!({"name": "bad", "kind": "qbittorrent", "base_url": "ftp://127.0.0.1:1"}),
        json!({"name": "bad", "kind": "qbittorrent", "base_url": "http://127.0.0.1:1", "timeout_secs": 0}),
        json!({"name": "bad", "kind": "qbittorrent", "base_url": "http://127.0.0.1:1", "unknown": true}),
        json!({"name": "bad", "kind": "deluge", "base_url": "http://127.0.0.1:1"}),
    ] {
        let response = app
            .request(
                Method::POST,
                "/api/v1/downloaders",
                Auth::Bearer(&admin.access_token),
                Some(&invalid),
            )
            .await;
        assert!(
            matches!(
                response.status,
                StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT
            ),
            "expected rejection for {invalid}, got {}",
            response.status
        );
    }
    let control_url = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "control-url",
                "kind": "qbittorrent",
                "base_url": "http://example.com/\nfoo"
            })),
        )
        .await;
    assert_eq!(
        control_url.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        control_url.text()
    );
    assert_eq!(control_url.json()["code"], "validation_error");

    let duplicate = create_downloader(
        &app,
        &admin.access_token,
        "QB-MAIN-RENAMED",
        "qbittorrent",
        &base,
        QB_PASSWORD,
        false,
        true,
    )
    .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);

    // EmptyQuery 与未知字段。
    let query_rejected = app
        .request(
            Method::GET,
            &format!("/api/v1/downloaders/{qb_id}?token=abc"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(query_rejected.status, StatusCode::UNPROCESSABLE_ENTITY);
    let unknown_patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{qb_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"password": "[REDACTED]", "unexpected": 1})),
        )
        .await;
    assert_eq!(unknown_patch.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 普通用户只能看到启用下载器选项，且不能执行管理操作。
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let _ = alice_id;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let options = app
        .request(
            Method::GET,
            "/api/v1/downloaders?page=1&page_size=20",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(options.status, StatusCode::OK, "{}", options.text());
    let options = options.json();
    assert_eq!(options["total"], 2);
    for item in options["items"].as_array().expect("options") {
        assert!(item.get("password").is_none());
        assert!(item.get("username").is_none());
        assert!(item.get("base_url").is_none());
        assert_eq!(item.as_object().expect("object").len(), 4);
    }
    assert!(!options.to_string().contains(QB_PASSWORD));
    for (method, path, body) in [
        (
            Method::POST,
            "/api/v1/downloaders".to_owned(),
            Some(json!({"name": "x", "kind": "qbittorrent", "base_url": "http://127.0.0.1:1"})),
        ),
        (Method::GET, format!("/api/v1/downloaders/{qb_id}"), None),
        (
            Method::PATCH,
            format!("/api/v1/downloaders/{qb_id}"),
            Some(json!({"name": "x"})),
        ),
        (Method::DELETE, format!("/api/v1/downloaders/{qb_id}"), None),
        (
            Method::POST,
            format!("/api/v1/downloaders/{qb_id}/test"),
            None,
        ),
    ] {
        let response = app
            .request(
                method,
                &path,
                Auth::Bearer(&alice.access_token),
                body.as_ref(),
            )
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "path {path}");
    }

    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloaders/{second_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let missing = app
        .request(
            Method::GET,
            &format!("/api/v1/downloaders/{second_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn p0_end_to_end_search_scrape_torrent_push_track_and_control() {
    let app = TestApp::new("p4-e2e").await;
    let (admin, _) = app.bootstrap_admin("p4-e2e").await;
    let tmdb_addr = spawn_router(tmdb_router()).await;
    let pt = PtMock {
        hits: Arc::new(AtomicUsize::new(0)),
    };
    let pt_addr = spawn_router(pt_router(pt.clone())).await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let tr = TrMock::new();
    let tr_addr = spawn_router(tr_router(tr.clone())).await;

    put_setting(&app, &admin.access_token, "tmdb.api_key", json!("test-key")).await;
    put_setting(
        &app,
        &admin.access_token,
        "tmdb.base_url",
        json!(format!("http://{tmdb_addr}")),
    )
    .await;
    put_setting(&app, &admin.access_token, "douban.enabled", json!(false)).await;
    let site_id = create_site(
        &app,
        &admin.access_token,
        "MockPT",
        pt_addr,
        Some("session=pt-secret"),
        true,
    )
    .await;

    let qb_created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(
        qb_created.status,
        StatusCode::CREATED,
        "{}",
        qb_created.text()
    );
    let qb_id = qb_created.json()["id"].as_i64().expect("qb id");
    let tr_created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        false,
        true,
    )
    .await;
    assert_eq!(
        tr_created.status,
        StatusCode::CREATED,
        "{}",
        tr_created.text()
    );
    let tr_id = tr_created.json()["id"].as_i64().expect("tr id");

    let qb_test = app
        .request(
            Method::POST,
            &format!("/api/v1/downloaders/{qb_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(qb_test.json()["ok"], true, "{}", qb_test.text());
    let tr_test = app
        .request(
            Method::POST,
            &format!("/api/v1/downloaders/{tr_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tr_test.json()["ok"], true, "{}", tr_test.text());
    assert_eq!(tr_test.json()["version"], "4.0.6");

    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let options = app
        .request(
            Method::GET,
            "/api/v1/downloaders",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(options.status, StatusCode::OK);
    assert_eq!(options.json()["total"], 2);

    // 搜：TMDB 刮削 + 站点 JSON 搜索 + 评分排序。
    let search = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb/550?media_type=movie&page=1&page_size=10",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(search.status, StatusCode::OK, "{}", search.text());
    let search = search.json();
    assert_eq!(search["total"], 2, "{}", search);
    let items = search["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    let best = items
        .iter()
        .max_by(|left, right| {
            let left_score = left["score_breakdown"]["total"].as_f64().unwrap_or(0.0);
            let right_score = right["score_breakdown"]["total"].as_f64().unwrap_or(0.0);
            left_score
                .partial_cmp(&right_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .expect("best item");
    let torrent = &best["torrent_info"];
    let enclosure = torrent["enclosure"].as_str().expect("enclosure").to_owned();
    let title = torrent["title"].as_str().expect("title").to_owned();
    assert_eq!(
        title, "Fight Club 1999 2160p WEB-DL HDR",
        "highest score wins"
    );
    assert!(
        enclosure.ends_with("/dl/2.torrent"),
        "enclosure: {enclosure}"
    );
    let expected_hash = parse_torrent(&torrent_bytes(&title))
        .expect("parse torrent")
        .info_hash;

    // torrent_cache 必须与指定 site_id 的域名一致，否则 422 且不产生任务。
    let other_site_id = create_site(
        &app,
        &admin.access_token,
        "OtherPT",
        pt_addr,
        Some("session=pt-secret"),
        true,
    )
    .await;
    let cache = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache?page=1&page_size=10",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(cache.status, StatusCode::OK, "{}", cache.text());
    let cache_body = cache.json();
    let cache_hash = cache_body["items"]
        .as_array()
        .expect("cache items")
        .iter()
        .find(|item| {
            item["domain"]
                .as_str()
                .is_some_and(|domain| domain.eq_ignore_ascii_case("MockPT.example"))
        })
        .and_then(|item| item["hash"].as_str())
        .expect("MockPT cache hash")
        .to_owned();
    let mismatch = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "torrent_cache": cache_hash,
                "site_id": other_site_id
            })),
        )
        .await;
    assert_eq!(
        mismatch.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        mismatch.text()
    );
    assert_eq!(mismatch.json()["code"], "validation_error");
    let before_submit = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(before_submit.json()["total"], 0);

    // 下：带加密站点 Cookie 拉取 .torrent，算 infohash，推送 qBittorrent，写任务表。
    let created = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": enclosure,
                "site_id": site_id,
                "media_type": "movie",
                "media_source": "tmdb",
                "media_id": "550",
                "category": "movie",
                "tags": ["pt", "4k"]
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    assert_eq!(created["info_hash"], expected_hash);
    assert_eq!(created["duplicate"], false);
    assert_eq!(created["status"], "queued");
    assert_eq!(created["media_type"], "movie");
    assert_eq!(created["media_source"], "tmdb");
    assert_eq!(created["media_id"], "550");
    assert_eq!(created["site_name"], "MockPT");
    assert_eq!(created["title"], title);
    assert_eq!(created["user_id"], alice_id);
    assert_eq!(created["downloader_id"], qb_id);
    assert!(pt.hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(qb.torrents().len(), 1);
    assert_eq!(qb.torrents()[0]["category"], "movie");
    assert_eq!(qb.torrents()[0]["tags"], "pt,4k");

    // 追踪：实时合并进度与元信息。
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    let live = live.json();
    assert_eq!(live["total"], 1);
    assert_eq!(live["page"], 1);
    assert_eq!(live["page_size"], 20);
    assert_eq!(live["warnings"], json!([]));
    let item = &live["items"][0];
    assert_eq!(item["info_hash"], expected_hash);
    assert_eq!(item["status"], "downloading");
    assert_eq!(item["progress"], 0.25);
    assert_eq!(item["media_type"], "movie");
    assert_eq!(item["media_source"], "tmdb");
    assert_eq!(item["site_name"], "MockPT");
    assert_eq!(item["user_id"], alice_id);
    assert_eq!(item["downloader_id"], qb_id);
    assert_eq!(item["title"], title);

    let filtered = app
        .request(
            Method::GET,
            &("/api/v1/downloads?downloader_id=".to_owned() + &qb_id.to_string()),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(filtered.status, StatusCode::OK);
    assert_eq!(filtered.json()["total"], 1);
    let paused_filter = app
        .request(
            Method::GET,
            "/api/v1/downloads?status=paused",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(paused_filter.json()["total"], 0);
    let bad_status = app
        .request(
            Method::GET,
            "/api/v1/downloads?status=bogus",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(bad_status.status, StatusCode::UNPROCESSABLE_ENTITY);
    let bad_page = app
        .request(
            Method::GET,
            "/api/v1/downloads?page=0",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(bad_page.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 暂停 / 恢复 / 更新 / 删除。
    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{expected_hash}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["items"][0]["status"], "paused");
    let resume = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{expected_hash}/resume"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(resume.status, StatusCode::NO_CONTENT);
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["items"][0]["status"], "downloading");

    let updated = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{qb_id}/{expected_hash}"),
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "download_limit": 2048,
                "upload_limit": 0,
                "category": "anime",
                "tags": ["hd"],
                "save_path": "/downloads/moved",
                "ratio_limit": 2.0
            })),
        )
        .await;
    assert_eq!(updated.status, StatusCode::OK, "{}", updated.text());
    let updated = updated.json();
    assert_eq!(updated["save_path"], "/downloads/moved");
    assert_eq!(updated["category"], "anime");
    assert_eq!(updated["tags"], json!(["hd"]));
    let mock_torrent = &qb.torrents()[0];
    assert_eq!(mock_torrent["save_path"], "/downloads/moved");
    assert_eq!(mock_torrent["category"], "anime");
    assert_eq!(mock_torrent["tags"], "hd");
    assert_eq!(mock_torrent["dl_limit"], 2048);
    assert_eq!(mock_torrent["up_limit"], -1);
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["items"][0]["save_path"], "/downloads/moved");
    assert_eq!(live["items"][0]["download_limit"], 2048);
    assert_eq!(live["items"][0]["upload_limit"], Value::Null);

    // Transmission 任务：同站点 Cookie 拉取另一个 .torrent -> base64 metainfo。
    let second_enclosure = format!("http://{pt_addr}/dl/1.torrent");
    let second_title = "Fight Club 1999 1080p BluRay x264";
    let second_hash = parse_torrent(&torrent_bytes(second_title))
        .expect("parse second")
        .info_hash;
    let tr_created = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": second_enclosure,
                "site_id": site_id,
                "downloader_id": tr_id,
                "media_type": "movie",
                "media_source": "tmdb",
                "media_id": "550"
            })),
        )
        .await;
    assert_eq!(
        tr_created.status,
        StatusCode::CREATED,
        "{}",
        tr_created.text()
    );
    assert_eq!(tr_created.json()["info_hash"], second_hash);
    assert_eq!(tr.torrents().len(), 1);
    let tr_live = app
        .request(
            Method::GET,
            &format!("/api/v1/downloads?downloader_id={tr_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(tr_live.status, StatusCode::OK);
    assert_eq!(tr_live.json()["total"], 1);
    assert_eq!(tr_live.json()["items"][0]["status"], "downloading");
    assert_eq!(tr_live.json()["items"][0]["title"], second_title);
    let tr_pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{second_hash}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        tr_pause.status,
        StatusCode::NO_CONTENT,
        "{}",
        tr_pause.text()
    );
    let tr_live = app
        .request(
            Method::GET,
            &format!("/api/v1/downloads?downloader_id={tr_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(tr_live["items"][0]["status"], "paused");
    let tr_resume = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{second_hash}/resume"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(tr_resume.status, StatusCode::NO_CONTENT);
    let tr_delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{tr_id}/{second_hash}?delete_files=true"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(
        tr_delete.status,
        StatusCode::NO_CONTENT,
        "{}",
        tr_delete.text()
    );
    assert!(tr.torrents().is_empty());
    assert_eq!(tr.last_delete_local(), Some(true));

    // 超管视角与历史记录。
    let admin_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(admin_live["total"], 1);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history?page=1&page_size=10",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(history.status, StatusCode::OK, "{}", history.text());
    let history = history.json();
    assert_eq!(history["total"], 2);
    assert_eq!(history["items"][0]["status"], "deleted");
    assert_eq!(history["items"][0]["info_hash"], second_hash);
    assert_eq!(history["items"][1]["info_hash"], expected_hash);
    assert_eq!(history["items"][1]["status"], "queued");
    let admin_history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(admin_history["total"], 2);

    // qBittorrent 删除默认 delete_files=false。
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{qb_id}/{expected_hash}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());
    assert_eq!(qb.last_delete_files().as_deref(), Some("false"));
    assert!(qb.torrents().is_empty());
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 0);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["items"][0]["status"], "deleted");
}

#[tokio::test]
async fn ssrf_inactive_site_foreign_tasks_and_offline_downloader_isolation() {
    let app = TestApp::new("p4-security").await;
    let (admin, _) = app.bootstrap_admin("p4-security").await;
    let pt = PtMock {
        hits: Arc::new(AtomicUsize::new(0)),
    };
    let pt_addr = spawn_router(pt_router(pt.clone())).await;
    let (internal_router, internal_hits) = internal_router();
    let internal_addr = spawn_router(internal_router).await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;

    let active_site = create_site(
        &app,
        &admin.access_token,
        "ActivePT",
        pt_addr,
        Some("session=pt-secret"),
        true,
    )
    .await;
    let inactive_site = create_site(
        &app,
        &admin.access_token,
        "InactivePT",
        internal_addr,
        None,
        false,
    )
    .await;
    let internal_site = create_site(
        &app,
        &admin.access_token,
        "InternalPT",
        internal_addr,
        None,
        true,
    )
    .await;
    let qb_created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    let qb_id = qb_created.json()["id"].as_i64().expect("qb id");
    let offline_created = create_downloader(
        &app,
        &admin.access_token,
        "qb-offline",
        "qbittorrent",
        "http://127.0.0.1:1",
        QB_PASSWORD,
        false,
        true,
    )
    .await;
    assert_eq!(offline_created.status, StatusCode::CREATED);
    let offline_id = offline_created.json()["id"].as_i64().expect("offline id");

    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let _ = bob_id;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;

    // 普通用户跨源 SSRF：站点 Cookie 不得被带去请求内网地址。
    let cross_origin = format!("http://{internal_addr}/secret.torrent");
    for body in [
        json!({"enclosure": cross_origin, "site_id": active_site}),
        json!({"enclosure": cross_origin}),
        json!({"enclosure": cross_origin, "site_id": inactive_site}),
    ] {
        let response = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&alice.access_token),
                Some(&body),
            )
            .await;
        assert!(
            matches!(
                response.status,
                StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "body {body} -> {} {}",
            response.status,
            response.text()
        );
    }
    assert_eq!(
        internal_hits.load(Ordering::SeqCst),
        0,
        "SSRF never fetched"
    );

    // 同源合法站点可抓取；普通用户可提交并创建任务。
    let legit = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": format!("http://{internal_addr}/secret.torrent"),
                "site_id": internal_site,
                "media_type": "movie"
            })),
        )
        .await;
    assert_eq!(legit.status, StatusCode::CREATED, "{}", legit.text());
    assert_eq!(internal_hits.load(Ordering::SeqCst), 1);
    let alice_hash = legit.json()["info_hash"].as_str().expect("hash").to_owned();
    assert_eq!(legit.json()["user_id"], alice_id);

    // 超管裸 HTTP 链接也不得访问回环/私网：必须走 external_get 的公网安全边界。
    let admin_bare = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": format!("http://{internal_addr}/secret.torrent"),
                "media_type": "movie"
            })),
        )
        .await;
    assert!(
        matches!(
            admin_bare.status,
            StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "bare loopback link must be rejected: {} {}",
        admin_bare.status,
        admin_bare.text()
    );
    assert_eq!(
        internal_hits.load(Ordering::SeqCst),
        1,
        "bare loopback link must never be fetched"
    );

    // Bob 看不到 Alice 的任务，也无法操作；重复提交同一 hash 返回 409。
    let bob_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(bob_live.status, StatusCode::OK);
    assert_eq!(bob_live.json()["total"], 0);
    let bob_history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await;
    assert_eq!(bob_history.json()["total"], 0);
    for (method, path, body) in [
        (
            Method::POST,
            format!("/api/v1/downloads/{qb_id}/{alice_hash}/pause"),
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/downloads/{qb_id}/{alice_hash}/resume"),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/v1/downloads/{qb_id}/{alice_hash}"),
            Some(json!({"download_limit": 10})),
        ),
        (
            Method::DELETE,
            format!("/api/v1/downloads/{qb_id}/{alice_hash}"),
            None,
        ),
    ] {
        let response = app
            .request(
                method,
                &path,
                Auth::Bearer(&bob.access_token),
                body.as_ref(),
            )
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "path {path}");
    }
    let duplicate = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({
                "enclosure": format!("http://{internal_addr}/secret.torrent"),
                "site_id": internal_site
            })),
        )
        .await;
    assert_eq!(
        duplicate.status,
        StatusCode::CONFLICT,
        "{}",
        duplicate.text()
    );
    let alice_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(
        alice_live["total"], 1,
        "rejected bare link must not take over ownership from alice"
    );
    assert_eq!(alice_live["items"][0]["user_id"], alice_id);
    let admin_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(admin_live["total"], 1);
    assert_eq!(admin_live["items"][0]["user_id"], alice_id);

    // 超管仍可操作他人任务。
    let admin_pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{alice_hash}/pause"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        admin_pause.status,
        StatusCode::NO_CONTENT,
        "{}",
        admin_pause.text()
    );

    // 离线下载器故障隔离：健康下载器结果仍返回，离线下载器进入 warnings。
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    let live = live.json();
    assert_eq!(live["total"], 1);
    assert_eq!(live["items"][0]["downloader_id"], qb_id);
    assert_eq!(live["items"][0]["user_id"], alice_id);
    let warnings = live["warnings"].as_array().expect("warnings");
    assert!(
        warnings
            .iter()
            .any(|warning| warning["downloader_id"] == offline_id),
        "warnings: {warnings:?}"
    );
    for warning in warnings {
        let text = warning.to_string();
        assert!(!text.contains(QB_PASSWORD));
    }

    // 停用站点后，普通用户即使带正确 site_id 也被拒绝。
    let deactivate = app
        .request(
            Method::PATCH,
            &format!("/api/v1/sites/{internal_site}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_active": false})),
        )
        .await;
    assert_eq!(deactivate.status, StatusCode::OK, "{}", deactivate.text());
    let hits_before = internal_hits.load(Ordering::SeqCst);
    let inactive = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": format!("http://{internal_addr}/secret.torrent"),
                "site_id": internal_site
            })),
        )
        .await;
    assert_eq!(
        inactive.status,
        StatusCode::FORBIDDEN,
        "{}",
        inactive.text()
    );
    assert_eq!(internal_hits.load(Ordering::SeqCst), hits_before);
}

#[tokio::test]
async fn regular_user_cannot_claim_or_control_remote_qb_torrent() {
    let app = TestApp::new("p4-c1-qb").await;
    let (admin, _) = app.bootstrap_admin("p4-c1-qb").await;
    let qb = QbMock::new(QB_PASSWORD);
    let hash = "1111111111111111111111111111111111111111";
    qb.inner.lock().expect("qb lock").torrents.push(qb_torrent(
        hash,
        "Native.Task",
        "/native",
        "native-cat",
        "native-tag",
        "downloading",
    ));
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let _ = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Claimed.Title",
                "save_path": "/claimed",
                "category": "claimed",
                "tags": ["claimed"]
            })),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "torrent_already_exists");

    let list = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(list.json()["total"], 0);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        history.json()["total"],
        0,
        "denied claim must not insert a row"
    );

    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{hash}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NOT_FOUND, "{}", pause.text());
    let patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{qb_id}/{hash}"),
            Auth::Bearer(&alice.access_token),
            Some(&json!({"category": "hijack"})),
        )
        .await;
    assert_eq!(patch.status, StatusCode::NOT_FOUND, "{}", patch.text());
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{qb_id}/{hash}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NOT_FOUND, "{}", delete.text());

    let remote = qb.torrents();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["name"], "Native.Task");
    assert_eq!(remote[0]["save_path"], "/native");
    assert_eq!(remote[0]["category"], "native-cat");
    assert_eq!(remote[0]["tags"], "native-tag");
    assert_eq!(remote[0]["state"], "downloading");

    let adopted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enclosure": magnet, "title": "Admin.Adopted"})),
        )
        .await;
    assert_eq!(adopted.status, StatusCode::CREATED, "{}", adopted.text());
    let adopted = adopted.json();
    assert_eq!(adopted["duplicate"], true);
    assert_eq!(adopted["user_id"], admin.user["id"]);
    assert_eq!(adopted["info_hash"], hash);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["user_id"], admin.user["id"]);
    let remote = qb.torrents();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["name"], "Native.Task");
    assert_eq!(remote[0]["category"], "native-cat");
}

#[tokio::test]
async fn regular_user_cannot_claim_remote_transmission_torrent_or_change_limits() {
    let app = TestApp::new("p4-c1-tr").await;
    let (admin, _) = app.bootstrap_admin("p4-c1-tr").await;
    let tr = TrMock::new();
    let hash = "3333333333333333333333333333333333333333";
    tr.inner.lock().expect("tr lock").torrents.push(json!({
        "id": 99,
        "hashString": hash,
        "name": "Native.Task",
        "status": 4,
        "percentDone": 0.25,
        "rateDownload": 1000,
        "rateUpload": 200,
        "eta": 60,
        "totalSize": 2048,
        "downloadDir": "/native",
        "labels": ["native-tag"],
        "uploadRatio": 0.5,
        "error": 0,
        "errorString": "",
        "addedDate": 1_700_000_000,
        "doneDate": 0,
        "downloadLimit": 2048,
        "uploadLimit": 1024,
        "downloadLimited": true,
        "uploadLimited": true,
        "peersSendingToUs": 2,
        "peersGettingFromUs": 1,
        "isFinished": false
    }));
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");
    let _ = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Claimed.Title",
                "download_limit": 1_048_576,
                "upload_limit": 1024
            })),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "torrent_already_exists");
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(history.json()["total"], 0);

    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{hash}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NOT_FOUND);
    let patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{tr_id}/{hash}"),
            Auth::Bearer(&alice.access_token),
            Some(&json!({"download_limit": 1024})),
        )
        .await;
    assert_eq!(patch.status, StatusCode::NOT_FOUND);
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{tr_id}/{hash}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NOT_FOUND);

    let remote = tr.torrents();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["downloadLimit"], 2048);
    assert_eq!(remote[0]["uploadLimit"], 1024);
    assert_eq!(remote[0]["downloadLimited"], true);
    assert_eq!(remote[0]["uploadLimited"], true);
    assert_eq!(remote[0]["labels"], json!(["native-tag"]));
    assert_eq!(remote[0]["downloadDir"], "/native");
    assert_eq!(remote[0]["name"], "Native.Task");

    let adopted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Admin.Adopted",
                "download_limit": 999_999,
                "upload_limit": 2048
            })),
        )
        .await;
    assert_eq!(adopted.status, StatusCode::CREATED, "{}", adopted.text());
    let adopted = adopted.json();
    assert_eq!(adopted["duplicate"], true);
    assert_eq!(adopted["user_id"], admin.user["id"]);
    assert_eq!(adopted["info_hash"], hash);
    let remote = tr.torrents();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["downloadLimit"], 2048);
    assert_eq!(remote[0]["uploadLimit"], 1024);
    assert_eq!(remote[0]["downloadLimited"], true);
    assert_eq!(remote[0]["uploadLimited"], true);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["user_id"], admin.user["id"]);
}

#[tokio::test]
async fn concurrent_same_hash_submissions_keep_only_winners_metadata() {
    let app = TestApp::new("p4-c2-race").await;
    let (admin, _) = app.bootstrap_admin("p4-c2-race").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let hash = "4444444444444444444444444444444444444444";
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let alice_body = json!({
        "enclosure": magnet,
        "title": "Alice.Title",
        "save_path": "/alice",
        "category": "alice",
        "tags": ["alice"]
    });
    let bob_body = json!({
        "enclosure": magnet,
        "title": "Bob.Title",
        "save_path": "/bob",
        "category": "bob",
        "tags": ["bob"]
    });
    let (alice_res, bob_res) = tokio::join!(
        app.request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&alice_body),
        ),
        app.request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&bob_body),
        )
    );
    let alice_created = alice_res.status == StatusCode::CREATED;
    let bob_created = bob_res.status == StatusCode::CREATED;
    assert!(
        alice_created ^ bob_created,
        "alice={} {}; bob={} {}",
        alice_res.status,
        alice_res.text(),
        bob_res.status,
        bob_res.text()
    );
    let loser = if alice_created { &bob_res } else { &alice_res };
    assert_eq!(loser.status, StatusCode::CONFLICT, "{}", loser.text());
    assert!(matches!(
        loser.json()["code"].as_str(),
        Some("download_task_exists" | "torrent_already_exists")
    ));

    let (winner_user_id, expected_title, expected_save, expected_cat, expected_tag) =
        if alice_created {
            (alice_id, "Alice.Title", "/alice", "alice", "alice")
        } else {
            (bob_id, "Bob.Title", "/bob", "bob", "bob")
        };
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    let row = &history["items"][0];
    assert_eq!(row["info_hash"], hash);
    assert_eq!(row["user_id"], winner_user_id);
    assert_eq!(row["title"], expected_title);
    assert_eq!(row["save_path"], expected_save);
    assert_eq!(row["category"], expected_cat);
    assert_eq!(row["tags"], json!([expected_tag]));
    assert_eq!(row["status"], "queued");

    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 1);
    let item = &live["items"][0];
    assert_eq!(item["info_hash"], hash);
    assert_eq!(item["user_id"], winner_user_id);
    assert_eq!(item["title"], expected_title);
    assert_eq!(item["save_path"], expected_save);
    assert_eq!(item["category"], expected_cat);
    assert_eq!(item["tags"], json!([expected_tag]));
    assert_eq!(item["status"], "downloading");
    assert!(item["task_id"].is_i64());
    let remote = qb.torrents();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["save_path"], expected_save);
    assert_eq!(remote[0]["category"], expected_cat);
    assert_eq!(remote[0]["tags"], expected_tag);
}

#[tokio::test]
async fn engine_adopts_canonical_v2_hash_from_downloader() {
    let app = TestApp::new("p4-canonical").await;
    let (admin, _) = app.bootstrap_admin("p4-canonical").await;
    let tr = TrMock::new();
    let canonical = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    tr.inner.lock().expect("tr lock").canonical_v2_hash = Some(canonical.to_owned());
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let v2 = "ab".repeat(32);
    let magnet = format!("magnet:?xt=urn:btmh:{v2}&dn=V2.Release");
    let response = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "V2.Release"})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    let response = response.json();
    assert_eq!(response["info_hash"], canonical);
    assert_eq!(response["user_id"], alice_id);

    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], canonical);

    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 1);
    assert_eq!(live["items"][0]["info_hash"], canonical);
    assert_eq!(live["items"][0]["status"], "downloading");
    assert_eq!(live["items"][0]["title"], "V2.Release");

    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{canonical}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["items"][0]["status"], "paused");

    let _ = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({"enclosure": magnet})),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "download_task_exists");
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["user_id"], alice_id);

    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{tr_id}/{canonical}?delete_files=true"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());
    assert!(tr.torrents().is_empty());
    assert_eq!(tr.last_delete_local(), Some(true));
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 0);
}

#[tokio::test]
async fn regular_user_cannot_claim_native_qb_torrent_when_add_returns_ok() {
    let app = TestApp::new("p4-g1-qb").await;
    let (admin, _) = app.bootstrap_admin("p4-g1-qb").await;
    let qb = QbMock::new(QB_PASSWORD);
    let hash = "6666666666666666666666666666666666666666";
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.always_ok_add = true;
        inner.torrents.push(qb_torrent(
            hash,
            "Native.Task",
            "/native",
            "native-cat",
            "native-tag",
            "downloading",
        ));
    }
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let _ = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Claimed.Title",
                "save_path": "/claimed",
                "category": "claimed",
                "tags": ["claimed"]
            })),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "torrent_already_exists");
    assert_eq!(
        qb.add_requests(),
        0,
        "preflight duplicate must not issue POST /torrents/add"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(history.json()["total"], 0);
    let remote = qb.torrents();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["name"], "Native.Task");
    assert_eq!(remote[0]["save_path"], "/native");
    assert_eq!(remote[0]["category"], "native-cat");
    assert_eq!(remote[0]["tags"], "native-tag");
    assert_eq!(remote[0]["state"], "downloading");

    let adopted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enclosure": magnet, "title": "Admin.Adopted"})),
        )
        .await;
    assert_eq!(adopted.status, StatusCode::CREATED, "{}", adopted.text());
    let adopted = adopted.json();
    assert_eq!(adopted["duplicate"], true);
    assert_eq!(adopted["user_id"], admin.user["id"]);
    assert_eq!(adopted["info_hash"], hash);
    assert_eq!(
        qb.add_requests(),
        0,
        "superuser adoption also relies on preflight"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["user_id"], admin.user["id"]);
}

#[tokio::test]
async fn in_flight_pause_cannot_mutate_task_recreated_by_another_user() {
    let app = TestApp::new("p4-n1-pause").await;
    let (admin, _) = app.bootstrap_admin("p4-n1-pause").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let hash = "7777777777777777777777777777777777777777";
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let alice_created = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Alice.Old",
                "save_path": "/alice",
                "category": "alice",
                "tags": ["alice"]
            })),
        )
        .await;
    assert_eq!(
        alice_created.status,
        StatusCode::CREATED,
        "{}",
        alice_created.text()
    );
    let alice_created = alice_created.json();
    assert_eq!(alice_created["user_id"], alice_id);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.pause_started = Some(Arc::clone(&started));
        inner.pause_release = Some(Arc::clone(&release));
    }
    let pause_path = format!("/api/v1/downloads/{qb_id}/{hash}/pause");
    let pause_request = app.request(
        Method::POST,
        &pause_path,
        Auth::Bearer(&alice.access_token),
        None,
    );
    let orchestrate = async {
        started.notified().await;
        assert!(
            app.state
                .download_tasks
                .delete_by_key(qb_id, hash)
                .await
                .expect("delete old row")
        );
        qb.inner.lock().expect("qb lock").torrents.clear();
        let bob_created = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&bob.access_token),
                Some(&json!({
                    "enclosure": magnet,
                    "title": "Bob.New",
                    "save_path": "/bob",
                    "category": "bob",
                    "tags": ["bob"]
                })),
            )
            .await;
        release.notify_one();
        bob_created
    };
    let (pause_response, bob_response) = tokio::join!(pause_request, orchestrate);
    assert_eq!(
        pause_response.status,
        StatusCode::NOT_FOUND,
        "{}",
        pause_response.text()
    );
    assert_eq!(
        bob_response.status,
        StatusCode::CREATED,
        "{}",
        bob_response.text()
    );
    let bob_created = bob_response.json();
    assert_eq!(bob_created["user_id"], bob_id);
    assert_eq!(bob_created["info_hash"], hash);

    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    let row = &history["items"][0];
    assert_eq!(row["user_id"], bob_id);
    assert_eq!(row["title"], "Bob.New");
    assert_eq!(row["save_path"], "/bob");
    assert_eq!(row["category"], "bob");
    assert_eq!(row["tags"], json!(["bob"]));
    assert_eq!(row["status"], "queued");

    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 1);
    let item = &live["items"][0];
    assert_eq!(item["user_id"], bob_id);
    assert_eq!(item["title"], "Bob.New");
    assert_eq!(item["save_path"], "/bob");
    assert_eq!(item["category"], "bob");
    assert_eq!(item["tags"], json!(["bob"]));
}

#[tokio::test]
async fn qbittorrent_v2_only_canonical_hash_consistent_between_add_and_duplicate() {
    let app = TestApp::new("p4-qb-v2-canonical").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-v2-canonical").await;
    let qb = QbMock::new(QB_PASSWORD);
    qb.inner.lock().expect("qb lock").truncate_v2_hash = true;
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let v2 = "ab".repeat(32);
    let truncated = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btmh:{v2}&dn=V2.Only");
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "V2.Only"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first = first.json();
    assert_eq!(first["duplicate"], false);
    assert_eq!(first["info_hash"], truncated);
    assert_eq!(first["user_id"], alice_id);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], truncated);
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 1);
    assert_eq!(live["items"][0]["info_hash"], truncated);
    assert_eq!(live["items"][0]["status"], "downloading");

    let second = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "V2.Only"})),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second = second.json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["info_hash"], truncated);
    assert_eq!(second["user_id"], alice_id);
    assert_eq!(qb.add_requests(), 1, "duplicate must not POST add again");
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);

    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{truncated}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{qb_id}/{truncated}?delete_files=true"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());
    assert!(qb.torrents().is_empty());
}

#[tokio::test]
async fn remote_missing_cross_user_v2_submission_conflicts_before_add() {
    let app = TestApp::new("p4-qb-missing-remote").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-missing-remote").await;
    let qb = QbMock::new(QB_PASSWORD);
    qb.inner.lock().expect("qb lock").truncate_v2_hash = true;
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let _bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let v2 = "cd".repeat(32);
    let truncated = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btmh:{v2}&dn=V2.Owned");
    let bob_created = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Bob.Original",
                "save_path": "/bob",
                "category": "bob",
                "tags": ["bob"]
            })),
        )
        .await;
    assert_eq!(
        bob_created.status,
        StatusCode::CREATED,
        "{}",
        bob_created.text()
    );
    assert_eq!(bob_created.json()["info_hash"], truncated);
    assert_eq!(qb.add_requests(), 1);
    assert_eq!(qb.torrents().len(), 1);

    // 模拟 qB 远端条目被外部删除（本地任务行仍在）。
    qb.inner.lock().expect("qb lock").torrents.clear();
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Alice.Hijack",
                "save_path": "/alice",
                "category": "alice",
                "tags": ["alice"]
            })),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "download_task_exists");
    assert_eq!(
        qb.add_requests(),
        1,
        "ownership check must happen before POST add"
    );
    assert!(
        qb.torrents().is_empty(),
        "denied submission must not recreate remote torrent"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    let row = &history["items"][0];
    assert_eq!(row["info_hash"], truncated);
    assert_eq!(row["title"], "Bob.Original");
    assert_eq!(row["save_path"], "/bob");
    assert_eq!(row["category"], "bob");
    assert_eq!(row["tags"], json!(["bob"]));
    assert_eq!(row["status"], "queued");
}

#[tokio::test]
async fn qbittorrent_v2_only_torrent_submit_keeps_sha256_hash() {
    let app = TestApp::new("p4-qb-v2-torrent").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-v2-torrent").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let bytes = v2_only_torrent_bytes("V2.Only.Submit");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    let v2 = meta.info_hash.clone();
    assert_eq!(v2.len(), 64);
    assert_eq!(meta.info_hash_v2.as_deref(), Some(v2.as_str()));
    let torrent_addr = spawn_router(v2_torrent_router(bytes)).await;
    let site_id = create_site(&app, &admin.access_token, "V2PT", torrent_addr, None, true).await;
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let body = json!({
        "enclosure": format!("http://{torrent_addr}/v2.torrent"),
        "site_id": site_id,
        "title": "V2.Only.Submit",
        "save_path": "/alice",
        "category": "alice",
        "tags": ["alice"]
    });
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first = first.json();
    assert_eq!(first["duplicate"], false);
    assert_eq!(first["info_hash"], v2);
    assert_eq!(first["user_id"], alice_id);
    assert_eq!(first["title"], "V2.Only.Submit");
    assert_eq!(qb.add_requests(), 1);
    let torrents = qb.torrents();
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0]["hash"].as_str(), Some(v2.as_str()));
    assert_eq!(torrents[0]["name"].as_str(), Some("V2.Only.Submit"));
    let row = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v2)
        .await
        .expect("task lookup")
        .expect("task row");
    assert_eq!(row.info_hash, v2);

    let second = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second = second.json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["info_hash"], v2);
    assert_eq!(qb.add_requests(), 1, "duplicate must not POST add again");
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], v2);
}

#[tokio::test]
async fn qbittorrent_v2_only_torrent_submit_migrates_to_truncated_torrent_id() {
    let app = TestApp::new("p4-qb-v2-migrate").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-v2-migrate").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let bytes = v2_only_torrent_bytes("V2.Only.Migrate");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    let v2 = meta.info_hash.clone();
    let truncated = v2[..40].to_owned();
    let torrent_addr = spawn_router(v2_torrent_router(bytes)).await;
    let site_id = create_site(&app, &admin.access_token, "V2PT", torrent_addr, None, true).await;
    let _ = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let body = json!({
        "enclosure": format!("http://{torrent_addr}/v2.torrent"),
        "site_id": site_id,
        "title": "V2.Only.Migrate"
    });
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    assert_eq!(first.json()["info_hash"], v2);
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        assert_eq!(inner.torrents.len(), 1);
        inner.torrents[0]["hash"] = json!(truncated);
        inner.torrents[0]["infohash_v2"] = json!(v2);
    }
    let second = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second = second.json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["info_hash"], truncated);
    assert_eq!(
        qb.add_requests(),
        1,
        "prefix preflight must not POST add again"
    );
    let migrated = app
        .state
        .download_tasks
        .get_by_key(qb_id, &truncated)
        .await
        .expect("migrated lookup")
        .expect("migrated row");
    assert_eq!(migrated.info_hash, truncated);
    assert!(
        app.state
            .download_tasks
            .get_by_key(qb_id, &v2)
            .await
            .expect("old lookup")
            .is_none(),
        "old 64-bit key must be released"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], truncated);
}

#[tokio::test]
async fn transmission_v2_only_torrent_submit_keeps_sha256_hash() {
    let app = TestApp::new("p4-tr-v2-torrent").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-v2-torrent").await;
    let tr = TrMock::new();
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let bytes = v2_only_torrent_bytes("V2.Only.Transmission");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    let v2 = meta.info_hash.clone();
    assert_eq!(v2.len(), 64);
    assert_eq!(meta.info_hash_v2.as_deref(), Some(v2.as_str()));
    let torrent_addr = spawn_router(v2_torrent_router(bytes)).await;
    let site_id = create_site(&app, &admin.access_token, "V2PT", torrent_addr, None, true).await;
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let body = json!({
        "enclosure": format!("http://{torrent_addr}/v2.torrent"),
        "site_id": site_id,
        "title": "V2.Only.Transmission"
    });
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first = first.json();
    assert_eq!(first["duplicate"], false);
    assert_eq!(first["info_hash"], v2);
    assert_eq!(first["user_id"], alice_id);
    let torrents = tr.torrents();
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0]["hashString"].as_str(), Some(v2.as_str()));
    let second = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second = second.json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["info_hash"], v2);
    assert_eq!(tr.torrents().len(), 1);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], v2);
}

#[tokio::test]
async fn transmission_v2_only_torrent_submit_adopts_truncated_candidate_prefix() {
    let app = TestApp::new("p4-tr-v2-prefix").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-v2-prefix").await;
    let tr = TrMock::new();
    let bytes = v2_only_torrent_bytes("V2.Only.Prefix");
    let meta = parse_torrent(&bytes).expect("v2-only parse");
    let v2 = meta.info_hash.clone();
    let truncated = v2[..40].to_owned();
    tr.inner.lock().expect("tr lock").canonical_v2_hash = Some(truncated.clone());
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let torrent_addr = spawn_router(v2_torrent_router(bytes)).await;
    let site_id = create_site(&app, &admin.access_token, "V2PT", torrent_addr, None, true).await;
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let body = json!({
        "enclosure": format!("http://{torrent_addr}/v2.torrent"),
        "site_id": site_id,
        "title": "V2.Only.Prefix"
    });
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first = first.json();
    assert_eq!(first["info_hash"], truncated);
    assert_eq!(first["user_id"], alice_id);
    let torrents = tr.torrents();
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0]["hashString"].as_str(), Some(truncated.as_str()));
    let second = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&body),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second = second.json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["info_hash"], truncated);
    assert_eq!(tr.torrents().len(), 1);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], truncated);
}

#[tokio::test]
async fn qbittorrent_btih_only_hybrid_submit_migrates_existing_row() {
    let app = TestApp::new("p4-qb-hybrid-submit").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-hybrid-submit").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let _bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let bytes = hybrid_torrent_bytes("Hybrid.Submit");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btih:{v1}&dn=Hybrid.Submit");
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Hybrid.Submit",
                "save_path": "/alice",
                "category": "alice",
                "tags": ["alice"]
            })),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let first = first.json();
    assert_eq!(first["duplicate"], false);
    assert_eq!(first["info_hash"], v1);
    assert_eq!(first["user_id"], alice_id);
    let original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("task lookup")
        .expect("task row");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        assert_eq!(inner.torrents.len(), 1);
        inner.torrents[0]["hash"] = json!(truncated_v2);
        inner.torrents[0]["infohash_v1"] = json!(v1);
        inner.torrents[0]["infohash_v2"] = json!(v2);
    }
    let second = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": magnet,
                "title": "Hybrid.Submit",
                "save_path": "/alice",
                "category": "alice",
                "tags": ["alice"]
            })),
        )
        .await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.text());
    let second = second.json();
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["info_hash"], truncated_v2);
    assert_eq!(second["user_id"], alice_id);
    assert_eq!(qb.add_requests(), 1, "resubmit must not POST add again");
    let migrated = app
        .state
        .download_tasks
        .get_by_key(qb_id, &truncated_v2)
        .await
        .expect("migrated lookup")
        .expect("migrated row");
    assert_eq!(migrated.id, original.id);
    assert_eq!(migrated.created_at, original.created_at);
    assert_eq!(migrated.user_id, alice_id);
    assert!(
        app.state
            .download_tasks
            .get_by_key(qb_id, &v1)
            .await
            .expect("old lookup")
            .is_none(),
        "old v1 key must be released"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1, "migration must keep a single row");
    assert_eq!(history["items"][0]["info_hash"], truncated_v2);
    assert_eq!(history["items"][0]["user_id"], alice_id);

    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({"enclosure": magnet, "title": "Bob.Hijack"})),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "download_task_exists");
    let btmh = format!("magnet:?xt=urn:btmh:{v2}&dn=Hybrid.Submit");
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({"enclosure": btmh, "title": "Bob.Hijack"})),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "download_task_exists");
    assert_eq!(
        qb.add_requests(),
        1,
        "conflicts must happen before POST add"
    );
    let admin_history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(admin_history["total"], 1);
}

#[tokio::test]
async fn qbittorrent_btih_only_hybrid_live_list_matches_alias_and_migrates() {
    let app = TestApp::new("p4-qb-hybrid-live").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-hybrid-live").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bytes = hybrid_torrent_bytes("Hybrid.Live");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btih:{v1}&dn=Hybrid.Live");
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "Hybrid.Live"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    assert_eq!(first.json()["info_hash"], v1);
    let original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("task lookup")
        .expect("task row");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents[0]["hash"] = json!(truncated_v2);
        inner.torrents[0]["infohash_v1"] = json!(v1);
        inner.torrents[0]["infohash_v2"] = json!(v2);
    }
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    let live = live.json();
    assert_eq!(live["total"], 1);
    assert_eq!(live["items"][0]["info_hash"], truncated_v2);
    assert_eq!(live["items"][0]["user_id"], alice_id);
    assert_eq!(live["items"][0]["status"], "downloading");
    let migrated = app
        .state
        .download_tasks
        .get_by_key(qb_id, &truncated_v2)
        .await
        .expect("migrated lookup")
        .expect("migrated row");
    assert_eq!(migrated.id, original.id);
    assert_eq!(migrated.created_at, original.created_at);
    assert_eq!(migrated.user_id, alice_id);
    assert!(
        app.state
            .download_tasks
            .get_by_key(qb_id, &v1)
            .await
            .expect("old lookup")
            .is_none()
    );
    let admin_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(admin_live["total"], 1, "admin must not see duplicate rows");
    assert_eq!(admin_live["items"][0]["user_id"], alice_id);
    assert_eq!(admin_live["items"][0]["info_hash"], truncated_v2);
}

#[tokio::test]
async fn qbittorrent_btih_only_hybrid_control_resolves_current_torrent_id() {
    let app = TestApp::new("p4-qb-hybrid-control").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-hybrid-control").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bytes = hybrid_torrent_bytes("Hybrid.Control");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btih:{v1}&dn=Hybrid.Control");
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "Hybrid.Control"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    assert_eq!(first.json()["info_hash"], v1);
    let original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("task lookup")
        .expect("task row");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents[0]["hash"] = json!(truncated_v2);
        inner.torrents[0]["infohash_v1"] = json!(v1);
        inner.torrents[0]["infohash_v2"] = json!(v2);
    }
    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{v1}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    assert_eq!(qb.torrents()[0]["state"], json!("pausedDL"));
    let migrated = app
        .state
        .download_tasks
        .get_by_key(qb_id, &truncated_v2)
        .await
        .expect("migrated lookup")
        .expect("migrated row");
    assert_eq!(migrated.id, original.id);
    assert_eq!(migrated.created_at, original.created_at);
    assert_eq!(migrated.user_id, alice_id);
    assert!(
        app.state
            .download_tasks
            .get_by_key(qb_id, &v1)
            .await
            .expect("old lookup")
            .is_none()
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], truncated_v2);
    assert_eq!(history["items"][0]["user_id"], alice_id);
    assert_eq!(history["items"][0]["status"], "paused");
    let resume = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{truncated_v2}/resume"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(resume.status, StatusCode::NO_CONTENT, "{}", resume.text());
    assert_eq!(qb.torrents()[0]["state"], json!("downloading"));
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(live["total"], 1);
    assert_eq!(live["items"][0]["info_hash"], truncated_v2);
    assert_eq!(live["items"][0]["user_id"], alice_id);
    assert_eq!(live["items"][0]["status"], "downloading");
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{qb_id}/{truncated_v2}?delete_files=true"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());
    assert!(qb.torrents().is_empty());
    assert_eq!(qb.last_delete_files().as_deref(), Some("true"));
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], truncated_v2);
    assert_eq!(history["items"][0]["status"], "deleted");
}

#[tokio::test]
async fn qbittorrent_preflight_beyond_2000_blocks_claim_before_add() {
    let app = TestApp::new("p4-qb-2005").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-2005").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let _ = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bytes = hybrid_torrent_bytes("Hybrid.Deep");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let mut torrents: Vec<Value> = (0..2_000)
        .map(|index| {
            let hash = format!("{:040x}", index + 1);
            qb_torrent(&hash, "Filler", "/downloads", "", "", "downloading")
        })
        .collect();
    let mut target = qb_torrent(
        &truncated_v2,
        "Hybrid.Deep",
        "/downloads",
        "",
        "",
        "downloading",
    );
    target["infohash_v1"] = json!(v1);
    target["infohash_v2"] = json!(v2);
    torrents.push(target);
    torrents.extend((2_001..2_005).map(|index| {
        let hash = format!("{:040x}", index);
        qb_torrent(&hash, "Trailing", "/downloads", "", "", "downloading")
    }));
    assert_eq!(torrents.len(), 2_005);
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents = torrents;
        inner.always_ok_add = true;
    }
    let magnet = format!("magnet:?xt=urn:btih:{v1}&dn=Hybrid.Deep");
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "Alice.Deep"})),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "torrent_already_exists");
    assert_eq!(qb.add_requests(), 0, "preflight must not POST add");
    assert_eq!(qb.torrents().len(), 2_005);
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(
        history["total"], 0,
        "denied claim must not create a task row"
    );
}

#[tokio::test]
async fn qbittorrent_multi_btih_magnet_smuggling_is_rejected_before_add() {
    let app = TestApp::new("p4-qb-multi-btih").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-multi-btih").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let h1 = "11".repeat(20);
    let h2 = "22".repeat(20);
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents.push(qb_torrent(
            &h1,
            "Native.H1",
            "/native",
            "",
            "",
            "downloading",
        ));
    }
    let h2_magnet = format!("magnet:?xt=urn:btih:{h2}");
    let owned = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": h2_magnet, "title": "Alice.H2"})),
        )
        .await;
    assert_eq!(owned.status, StatusCode::CREATED, "{}", owned.text());
    assert_eq!(owned.json()["info_hash"], h2);
    assert_eq!(qb.add_requests(), 1);
    for magnet in [
        format!("magnet:?xt=urn:btih:{h1}&xt=urn:btih:{h2}"),
        format!("magnet:?xt=urn:btih:{h2}&xt=urn:btih:{h1}"),
    ] {
        let denied = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&alice.access_token),
                Some(&json!({"enclosure": magnet, "title": "Smuggled.H1"})),
            )
            .await;
        assert_eq!(
            denied.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            denied.text()
        );
        let body = denied.json();
        assert_eq!(body["code"], "validation_error");
        assert_eq!(
            body["details"][0]["message"],
            "磁力链包含多个冲突的 info hash"
        );
    }
    assert_eq!(qb.add_requests(), 1, "rejected magnets must not POST add");
    assert!(
        app.state
            .download_tasks
            .get_by_key_or_alias(qb_id, &h1)
            .await
            .expect("H1 lookup")
            .is_none(),
        "H1 must not be claimed"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], h2);
    assert_eq!(history["items"][0]["user_id"], alice_id);
}

#[tokio::test]
async fn qbittorrent_forged_btih_btmh_cannot_claim_native_v1_task() {
    let app = TestApp::new("p4-qb-forged-hybrid").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-forged-hybrid").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let h1_v1 = "aa".repeat(20);
    let h2_v2 = "bb".repeat(32);
    let owned = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btmh:1220{h2_v2}"),
                "title": "Alice.V2",
                "save_path": "/alice-v2",
                "category": "alice-v2",
                "tags": ["alice-v2"]
            })),
        )
        .await;
    assert_eq!(owned.status, StatusCode::CREATED, "{}", owned.text());
    assert_eq!(owned.json()["info_hash"], h2_v2);
    assert_eq!(qb.add_requests(), 1);
    let original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &h2_v2)
        .await
        .expect("Alice task lookup")
        .expect("Alice v2 task");
    assert_eq!(original.alternate_hash, None);
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        let mut native = qb_torrent(&h1_v1, "Native.H1", "/native", "", "", "downloading");
        native["infohash_v1"] = json!(h1_v1);
        inner.torrents = vec![native];
    }
    for magnet in [
        format!("magnet:?xt=urn:btih:{h1_v1}&xt=urn:btmh:1220{h2_v2}"),
        format!("magnet:?xt=urn:btmh:1220{h2_v2}&xt=urn:btih:{h1_v1}"),
    ] {
        let denied = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&alice.access_token),
                Some(&json!({"enclosure": magnet, "title": "Forged.Claim"})),
            )
            .await;
        assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
        assert_eq!(denied.json()["code"], "torrent_already_exists");
    }
    assert_eq!(qb.add_requests(), 1, "forged claims must not POST add");
    assert_eq!(qb.torrents().len(), 1);
    let after = app
        .state
        .download_tasks
        .get_by_key(qb_id, &h2_v2)
        .await
        .expect("Alice task lookup after")
        .expect("Alice v2 task after");
    assert_eq!(after, original, "Alice task must not be mutated");
    assert!(
        app.state
            .download_tasks
            .get_by_key_or_alias(qb_id, &h1_v1)
            .await
            .expect("H1 lookup")
            .is_none(),
        "native H1 must not be claimed locally"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], h2_v2);
    assert_eq!(history["items"][0]["user_id"], alice_id);
}

#[tokio::test]
async fn qbittorrent_alternate_hash_blocks_claim_after_remote_deletion() {
    let app = TestApp::new("p4-qb-alias-deleted").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-alias-deleted").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let _bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;
    let bytes = hybrid_torrent_bytes("Hybrid.Alias");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btih:{v1}&dn=Hybrid.Alias");
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "Alice.Hybrid"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    assert_eq!(first.json()["info_hash"], v1);
    let original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("task lookup")
        .expect("task row");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents[0]["hash"] = json!(truncated_v2);
        inner.torrents[0]["infohash_v1"] = json!(v1);
        inner.torrents[0]["infohash_v2"] = json!(v2);
    }
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    assert_eq!(live.json()["total"], 1);
    let migrated = app
        .state
        .download_tasks
        .get_by_key(qb_id, &truncated_v2)
        .await
        .expect("migrated lookup")
        .expect("migrated row");
    assert_eq!(migrated.id, original.id);
    assert_eq!(migrated.created_at, original.created_at);
    assert_eq!(migrated.alternate_hash.as_deref(), Some(v1.as_str()));
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents.clear();
    }
    let denied = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({"enclosure": magnet, "title": "Bob.Hijack"})),
        )
        .await;
    assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
    assert_eq!(denied.json()["code"], "download_task_exists");
    assert_eq!(qb.add_requests(), 1, "Bob must not POST add");
    assert!(qb.torrents().is_empty());
    let alias = app
        .state
        .download_tasks
        .get_by_key_or_alias(qb_id, &v1)
        .await
        .expect("alias lookup")
        .expect("Alice row via alternate hash");
    assert_eq!(alias.id, original.id);
    assert_eq!(alias.info_hash, truncated_v2);
    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{v1}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NOT_FOUND, "{}", pause.text());
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1, "alias migration must keep one row");
    assert_eq!(history["items"][0]["info_hash"], truncated_v2);
    assert_eq!(history["items"][0]["user_id"], alice_id);
    assert_eq!(history["items"][0]["status"], "queued");
}

#[tokio::test]
async fn qbittorrent_live_list_does_not_render_conflicting_alias_task() {
    let app = TestApp::new("p4-qb-live-conflict").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-live-conflict").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bytes = hybrid_torrent_bytes("Hybrid.Conflict");
    let meta = parse_torrent(&bytes).expect("hybrid parse");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2 hash");
    let truncated_v2 = v2[..40].to_owned();
    let magnet = format!("magnet:?xt=urn:btih:{v1}&dn=Hybrid.Conflict");
    let first = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"enclosure": magnet, "title": "Alice.Conflict"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let alice_original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("Alice task lookup")
        .expect("Alice task");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents[0]["hash"] = json!(truncated_v2);
        inner.torrents[0]["infohash_v1"] = json!(v1);
        inner.torrents[0]["infohash_v2"] = json!(v2);
    }
    let bob_task = app
        .state
        .download_tasks
        .upsert(&NewDownloadTask {
            downloader_id: qb_id,
            user_id: bob_id,
            info_hash: truncated_v2.clone(),
            alternate_hash: None,
            title: "Bob.Target".to_owned(),
            site_id: None,
            site_name: None,
            media_type: MediaType::Unknown,
            media_source: None,
            media_id: None,
            season: None,
            episodes: None,
            save_path: Some("/bob".to_owned()),
            category: Some("bob".to_owned()),
            tags: vec!["bob".to_owned()],
            size_bytes: 0,
            status: DownloadStatus::Queued,
        })
        .await
        .expect("Bob task");
    let bob_hash = "dd".repeat(20);
    let migrated = app
        .state
        .download_tasks
        .migrate_info_hash(qb_id, &truncated_v2, &bob_hash, bob_id, bob_task.id)
        .await
        .expect("Bob migrate")
        .expect("Bob migrated row");
    assert_eq!(
        migrated.alternate_hash.as_deref(),
        Some(truncated_v2.as_str())
    );
    let admin_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_live.status, StatusCode::OK, "{}", admin_live.text());
    let admin_live = admin_live.json();
    assert_eq!(admin_live["total"], 1);
    assert_eq!(admin_live["items"][0]["info_hash"], truncated_v2);
    assert!(
        admin_live["items"][0]["user_id"].is_null(),
        "conflicting old task must not be rendered as new hash owner: {admin_live}"
    );
    assert!(admin_live["items"][0]["task_id"].is_null());
    let alice_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(alice_live.status, StatusCode::OK, "{}", alice_live.text());
    assert_eq!(
        alice_live.json()["total"],
        0,
        "conflicting old task must not be visible as Alice's new-hash task"
    );
    let alice_after = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("Alice task lookup after")
        .expect("Alice task after");
    assert_eq!(alice_after, alice_original);
    assert_eq!(alice_after.alternate_hash, None);
    let bob_after = app
        .state
        .download_tasks
        .get_by_key(qb_id, &bob_hash)
        .await
        .expect("Bob task lookup after")
        .expect("Bob task after");
    assert_eq!(
        bob_after.alternate_hash.as_deref(),
        Some(truncated_v2.as_str())
    );
}

#[tokio::test]
async fn qbittorrent_prefix_crafted_btmh_cannot_claim_native_v1_task() {
    let app = TestApp::new("p4-qb-prefix-crafted").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-prefix-crafted").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let h1 = "a".repeat(40);
    let h2 = format!("{h1}{}", "b".repeat(24));
    assert_eq!(h2.len(), 64);
    let native = {
        let mut native = qb_torrent(&h1, "Native.H1", "/native", "", "", "downloading");
        native["infohash_v1"] = json!(h1);
        native
    };
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents = vec![native.clone()];
    }
    let owned = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btmh:1220{h2}"),
                "title": "Alice.Prefix",
                "save_path": "/alice-prefix",
                "category": "alice-prefix",
                "tags": ["alice-prefix"]
            })),
        )
        .await;
    assert_eq!(owned.status, StatusCode::CREATED, "{}", owned.text());
    assert_eq!(owned.json()["info_hash"], h2);
    assert_eq!(qb.add_requests(), 1);
    let original = app
        .state
        .download_tasks
        .get_by_key(qb_id, &h2)
        .await
        .expect("Alice task lookup")
        .expect("Alice H2 task");
    assert_eq!(original.alternate_hash, None);
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents = vec![native];
    }
    for magnet in [
        format!("magnet:?xt=urn:btih:{h1}&xt=urn:btmh:1220{h2}"),
        format!("magnet:?xt=urn:btmh:1220{h2}&xt=urn:btih:{h1}"),
    ] {
        let denied = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&alice.access_token),
                Some(&json!({"enclosure": magnet, "title": "Prefix.Claim"})),
            )
            .await;
        assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
        assert_eq!(denied.json()["code"], "torrent_already_exists");
    }
    assert_eq!(qb.add_requests(), 1, "forged claims must not POST add");
    assert_eq!(qb.torrents().len(), 1);
    assert_eq!(qb.torrents()[0]["hash"], h1);
    assert!(
        app.state
            .download_tasks
            .get_by_key_or_alias(qb_id, &h1)
            .await
            .expect("H1 lookup")
            .is_none(),
        "native H1 must not be claimed locally"
    );
    let after = app
        .state
        .download_tasks
        .get_by_key(qb_id, &h2)
        .await
        .expect("Alice task lookup after")
        .expect("Alice H2 task after");
    assert_eq!(after, original, "Alice H2 task must not be mutated");
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert_eq!(history["items"][0]["info_hash"], h2);
    assert_eq!(history["items"][0]["user_id"], alice_id);
    let alice_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(
        alice_live["total"], 0,
        "Alice H2 must not be attributed to native H1"
    );
    let admin_live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(admin_live["total"], 1);
    assert!(admin_live["items"][0]["user_id"].is_null());
    assert!(admin_live["items"][0]["task_id"].is_null());
    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{h2}/pause"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NOT_FOUND, "{}", pause.text());
    assert_eq!(qb.torrents()[0]["state"], json!("downloading"));
    let unchanged = app
        .state
        .download_tasks
        .get_by_key(qb_id, &h2)
        .await
        .expect("Alice task lookup unchanged")
        .expect("Alice H2 task unchanged");
    assert_eq!(unchanged.info_hash, h2);
    assert_eq!(unchanged.alternate_hash, None);
    assert!(
        app.state
            .download_tasks
            .get_by_key_or_alias(qb_id, &h1)
            .await
            .expect("H1 lookup after pause")
            .is_none()
    );
}

#[tokio::test]
async fn qbittorrent_mixed_btih_btmh_preflight_blocks_native_hybrid_claim() {
    let app = TestApp::new("p4-qb-mixed-hybrid").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-mixed-hybrid").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let h1 = "11".repeat(20);
    let v2 = "22".repeat(32);
    let prefix = v2[..40].to_owned();
    let h2 = "33".repeat(32);
    assert_eq!(h1.len(), 40);
    assert_eq!(h2.len(), 64);
    assert_ne!(h2, v2);
    let native = {
        let mut native = qb_torrent(&prefix, "Native.Hybrid", "/native", "", "", "downloading");
        native["infohash_v1"] = json!(h1);
        native["infohash_v2"] = json!(v2);
        native
    };
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents = vec![native.clone()];
    }
    for magnet in [
        format!("magnet:?xt=urn:btih:{h1}&xt=urn:btmh:1220{h2}"),
        format!("magnet:?xt=urn:btmh:1220{h2}&xt=urn:btih:{h1}"),
    ] {
        let denied = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&alice.access_token),
                Some(&json!({"enclosure": magnet, "title": "Native.Hybrid.Claim"})),
            )
            .await;
        assert_eq!(denied.status, StatusCode::CONFLICT, "{}", denied.text());
        assert_eq!(denied.json()["code"], "torrent_already_exists");
    }
    assert_eq!(qb.add_requests(), 0, "preflight must block before POST add");
    assert_eq!(qb.torrents(), vec![native]);
    for hash in [&prefix, &h1, &h2] {
        assert!(
            app.state
                .download_tasks
                .get_by_key_or_alias(qb_id, hash)
                .await
                .expect("task lookup")
                .is_none(),
            "unexpected local task for {hash}"
        );
    }
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 0);
}

#[tokio::test]
async fn superuser_bare_torrent_links_enforce_public_network_boundary() {
    let app = TestApp::new("p4-bare-boundary").await;
    let (admin, _) = app.bootstrap_admin("p4-bare-boundary").await;
    let (internal_router, internal_hits) = internal_router();
    let internal_addr = spawn_router(internal_router).await;
    let port = internal_addr.port();
    let leak = "BARE-PASSKEY-DO-NOT-ECHO";
    // 先配置默认下载器，确保下面的断言命中 SSRF 公网边界而不是“未配置下载器”。
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let cases = [
        (format!("http://{internal_addr}/secret.torrent"), "loopback"),
        ("http://10.0.0.1/secret.torrent".to_owned(), "private"),
        (
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/x.torrent".to_owned(),
            "cloud-metadata-v4",
        ),
        (
            "http://[fd00:ec2::254]/latest/meta-data/x.torrent".to_owned(),
            "cloud-metadata-v6",
        ),
        ("http://[::1]/secret.torrent".to_owned(), "loopback-v6"),
        (
            format!("http://{internal_addr}/secret.torrent#fragment"),
            "fragment",
        ),
        (
            format!("http://user:{leak}@127.0.0.1:{port}/secret.torrent"),
            "userinfo",
        ),
        (
            format!("http://{internal_addr}/secret.torrent?passkey={leak}"),
            "passkey",
        ),
        ("ftp://example.com/x.torrent".to_owned(), "scheme"),
    ];
    for (url, label) in cases {
        let response = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&admin.access_token),
                Some(&json!({"enclosure": url, "media_type": "movie"})),
            )
            .await;
        let body = response.text();
        assert!(
            matches!(
                response.status,
                StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "{label} must be rejected with 4xx: {} {body}",
            response.status
        );
        assert!(
            !body.contains(leak),
            "{label} response must not echo URL credentials: {body}"
        );
    }
    assert_eq!(
        internal_hits.load(Ordering::SeqCst),
        0,
        "no bare link may reach loopback/metadata"
    );

    let internal_site = create_site(
        &app,
        &admin.access_token,
        "InternalPT",
        internal_addr,
        None,
        true,
    )
    .await;
    let allowed = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": format!("http://{internal_addr}/secret.torrent"),
                "site_id": internal_site,
                "media_type": "movie"
            })),
        )
        .await;
    assert_eq!(allowed.status, StatusCode::CREATED, "{}", allowed.text());
    assert_eq!(internal_hits.load(Ordering::SeqCst), 1);
}

async fn counted_target_router() -> (Router, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let target_hits = Arc::clone(&hits);
    let router = Router::new()
        .route(
            "/x.torrent",
            get(move || {
                let hits = Arc::clone(&target_hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "TORRENT-BYTES").into_response()
                }
            }),
        )
        .route(
            "/redirect",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/x.torrent")],
                )
                    .into_response()
            }),
        );
    (router, hits)
}

#[tokio::test]
async fn bare_external_get_proxy_child() {
    if std::env::var("BARE_EXTERNAL_PROXY_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let (target_router, target_hits) = counted_target_router().await;
    let target_addr = spawn_router(target_router).await;
    let url = url::Url::parse(&format!(
        "http://{target_addr}/x.torrent?passkey=CHILD-PASSKEY"
    ))
    .expect("url parses");
    let client = HttpClient::new(4, 2).expect("http client creates");
    let bytes = client
        .external_get(
            "torrent",
            &url,
            &[],
            std::time::Duration::from_secs(5),
            &["CHILD-PASSKEY", url.as_str()],
            true,
        )
        .await
        .expect("external_get bypasses host proxy");
    assert_eq!(bytes, b"TORRENT-BYTES".to_vec());
    assert_eq!(target_hits.load(Ordering::SeqCst), 1);
    println!("BARE_EXTERNAL_PROXY_OK");
}

#[tokio::test]
async fn bare_external_get_rejects_redirect_and_ignores_proxy_environment() {
    // 302 重定向：external_get 禁止跟随，且不得请求 Location 目标。
    let (target_router, target_hits) = counted_target_router().await;
    let target_addr = spawn_router(target_router).await;
    let redirect_url =
        url::Url::parse(&format!("http://{target_addr}/redirect")).expect("url parses");
    let client = HttpClient::new(4, 2).expect("http client creates");
    let error = client
        .external_get(
            "torrent",
            &redirect_url,
            &[],
            std::time::Duration::from_secs(5),
            &[],
            true,
        )
        .await
        .expect_err("redirect must be rejected");
    assert!(
        matches!(error, ClientError::Status { status: 302, .. }),
        "{error:?}"
    );
    assert_eq!(
        target_hits.load(Ordering::SeqCst),
        0,
        "redirect target must not be fetched"
    );

    // 环境代理：子进程中设置 HTTP(S)_PROXY/ALL_PROXY，external_get 必须直连目标。
    let (proxy_router, proxy_hits) = counted_target_router().await;
    let proxy_addr = spawn_router(proxy_router).await;
    let proxy_url = format!("http://{proxy_addr}");
    let exe = std::env::current_exe().expect("current test exe");
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["--exact", "bare_external_get_proxy_child", "--nocapture"])
            .env("BARE_EXTERNAL_PROXY_CHILD", "1")
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("ALL_PROXY", &proxy_url)
            .env("all_proxy", &proxy_url)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
    })
    .await
    .expect("child task joins")
    .expect("child process runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "bare external child failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("BARE_EXTERNAL_PROXY_OK"),
        "child did not report external_get success\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "external_get must not connect to HTTP_PROXY"
    );
}

#[tokio::test]
async fn downloader_path_mappings_api_crud_validation_and_persistence() {
    let app = TestApp::new("p4-downloader-path-mappings").await;
    let (admin, _) = app.bootstrap_admin("p4-mappings").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "mapped-qb",
                "kind": "qbittorrent",
                "base_url": "http://127.0.0.1:8080",
                "username": "admin",
                "password": QB_PASSWORD,
                "default_save_path": "/downloads/movies",
                "path_mappings": [
                    {"remote_prefix": "/downloads/", "local_prefix": "/media/movies/"},
                    {"remote_prefix": "D:\\Downloads\\", "local_prefix": "E:\\Media\\"}
                ],
                "is_default": false,
                "is_active": true,
                "timeout_secs": 3,
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created_body = created.json();
    let id = created_body["id"].as_i64().expect("id");
    assert_eq!(
        created_body["path_mappings"],
        json!([
            {"remote_prefix": "/downloads", "local_prefix": "/media/movies"},
            {"remote_prefix": "D:/Downloads", "local_prefix": "E:/Media"}
        ])
    );
    assert_eq!(created_body["password"], "[REDACTED]");
    assert!(!created.text().contains(QB_PASSWORD));
    let stored = app
        .state
        .downloaders
        .get_by_id(id)
        .await
        .expect("db read")
        .expect("record");
    assert_eq!(stored.path_mappings.len(), 2);

    // PATCH 缺省 path_mappings 保持原值。
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "mapped-qb-2"})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    assert_eq!(
        patched.json()["path_mappings"],
        created_body["path_mappings"]
    );

    // PATCH 替换与显式清空。
    let replaced = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "path_mappings": [{"remote_prefix": "/new", "local_prefix": "/local"}]
            })),
        )
        .await;
    assert_eq!(replaced.status, StatusCode::OK, "{}", replaced.text());
    assert_eq!(
        replaced.json()["path_mappings"],
        json!([{"remote_prefix": "/new", "local_prefix": "/local"}])
    );
    let cleared = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloaders/{id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path_mappings": []})),
        )
        .await;
    assert_eq!(cleared.status, StatusCode::OK, "{}", cleared.text());
    assert_eq!(cleared.json()["path_mappings"], json!([]));

    // 校验失败：..、控制字符、规范化后重复 remote_prefix。
    for mappings in [
        json!([{"remote_prefix": "/downloads/../etc", "local_prefix": "/media"}]),
        json!([{"remote_prefix": "/downloads", "local_prefix": "/media\nbad"}]),
        json!([
            {"remote_prefix": "/downloads/", "local_prefix": "/a"},
            {"remote_prefix": "/downloads", "local_prefix": "/b"}
        ]),
    ] {
        let response = app
            .request(
                Method::PATCH,
                &format!("/api/v1/downloaders/{id}"),
                Auth::Bearer(&admin.access_token),
                Some(&json!({"path_mappings": mappings})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text()
        );
    }
    let stored = app
        .state
        .downloaders
        .get_by_id(id)
        .await
        .expect("db read")
        .expect("record");
    assert!(
        stored.path_mappings.is_empty(),
        "rejected PATCH must not persist mappings"
    );

    let bad_create = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "bad-mapped",
                "kind": "qbittorrent",
                "base_url": "http://127.0.0.1:8080",
                "path_mappings": [{"remote_prefix": "/downloads", "local_prefix": "/local/../x"}]
            })),
        )
        .await;
    assert_eq!(
        bad_create.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_create.text()
    );
}

#[tokio::test]
async fn download_limits_tags_and_retry_auth_are_validated() {
    let app = TestApp::new("p4-validation-limits").await;
    let (admin, _) = app.bootstrap_admin("p4-validation-limits").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let hash = "44".repeat(20);
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let over = i32::MAX as u64;
    for field in ["download_limit", "upload_limit"] {
        let response = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&admin.access_token),
                Some(&json!({"enclosure": magnet, field: over})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}: {}",
            response.text()
        );
        assert!(response.text().contains(field));
    }
    let over_seeding = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enclosure": magnet, "seeding_time_limit": i32::MAX as u64 + 1})),
        )
        .await;
    assert_eq!(
        over_seeding.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        over_seeding.text()
    );
    let bad_tags = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enclosure": magnet, "tags": ["a,b"]})),
        )
        .await;
    assert_eq!(
        bad_tags.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_tags.text()
    );
    let bad_default_tags = app
        .request(
            Method::POST,
            "/api/v1/downloaders",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "bad-tags",
                "kind": "qbittorrent",
                "base_url": format!("http://{qb_addr}"),
                "default_tags": ["a,b"]
            })),
        )
        .await;
    assert_eq!(
        bad_default_tags.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_default_tags.text()
    );
    let submitted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"enclosure": magnet, "title": "Valid"})),
        )
        .await;
    assert_eq!(
        submitted.status,
        StatusCode::CREATED,
        "{}",
        submitted.text()
    );
    let bad_update = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{qb_id}/{hash}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"tags": ["a,b"]})),
        )
        .await;
    assert_eq!(
        bad_update.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_update.text()
    );
    let bad_update_limit = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{qb_id}/{hash}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"download_limit": over})),
        )
        .await;
    assert_eq!(
        bad_update_limit.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_update_limit.text()
    );
    let downloader = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("lookup")
        .expect("downloader");
    let controls = app.state.http.downloader_controls();
    controls.state(&downloader).mark_credentials_rejected();
    let default_poll = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(default_poll.status, StatusCode::OK);
    assert!(
        controls.state(&downloader).credentials_rejected(),
        "default polling must keep the rejected marker"
    );
    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{hash}/pause"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    assert!(
        !controls.state(&downloader).credentials_rejected(),
        "manual control must clear the rejected marker"
    );
    let bad_retry = app
        .request(
            Method::GET,
            "/api/v1/downloads?retry_auth=maybe",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        bad_retry.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_retry.text()
    );
    let retry = app
        .request(
            Method::GET,
            "/api/v1/downloads?retry_auth=true",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
}

#[tokio::test]
async fn qb_hybrid_submit_persists_alternate_hash_and_live_list_fills_missing_alias() {
    let app = TestApp::new("p4-alternate-persist").await;
    let (admin, _) = app.bootstrap_admin("p4-alternate-persist").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let admin_id = admin.user["id"].as_i64().expect("admin id");
    let hybrid_bytes = hybrid_torrent_bytes("Hybrid.Persist");
    let meta = omni_clients::parse_torrent(&hybrid_bytes).expect("parse hybrid");
    let v1 = meta.info_hash.clone();
    let v2 = meta.info_hash_v2.clone().expect("hybrid v2");
    let hybrid_router = Router::new().route(
        "/hybrid.torrent",
        get({
            let bytes = hybrid_bytes.clone();
            move || {
                let bytes = bytes.clone();
                async move { bytes }
            }
        }),
    );
    let site_addr = spawn_router(hybrid_router).await;
    let site_id = create_site(&app, &admin.access_token, "HybridPT", site_addr, None, true).await;
    let submitted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": format!("http://{site_addr}/hybrid.torrent"),
                "site_id": site_id,
                "title": "Hybrid.Persist"
            })),
        )
        .await;
    assert_eq!(
        submitted.status,
        StatusCode::CREATED,
        "{}",
        submitted.text()
    );
    let stored = app
        .state
        .download_tasks
        .get_by_key(qb_id, &v1)
        .await
        .expect("lookup")
        .expect("task");
    assert_eq!(stored.alternate_hash.as_deref(), Some(v2.as_str()));

    let fill_v1 = "33".repeat(20);
    let fill_v2 = "44".repeat(32);
    app.state
        .download_tasks
        .upsert(&NewDownloadTask {
            downloader_id: qb_id,
            user_id: admin_id,
            info_hash: fill_v1.clone(),
            alternate_hash: None,
            title: "Hybrid.Fill".to_owned(),
            site_id: None,
            site_name: None,
            media_type: MediaType::Unknown,
            media_source: None,
            media_id: None,
            season: None,
            episodes: None,
            save_path: Some("/downloads".to_owned()),
            category: None,
            tags: Vec::new(),
            size_bytes: 0,
            status: DownloadStatus::Downloading,
        })
        .await
        .expect("task upsert");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        let mut hybrid = qb_torrent(&fill_v1, "Hybrid.Fill", "/downloads", "", "", "uploading");
        hybrid["infohash_v1"] = json!(fill_v1);
        hybrid["infohash_v2"] = json!(fill_v2);
        inner.torrents.push(hybrid);
    }
    let live = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    let filled = app
        .state
        .download_tasks
        .get_by_key(qb_id, &fill_v1)
        .await
        .expect("lookup filled")
        .expect("filled task");
    assert_eq!(filled.alternate_hash.as_deref(), Some(fill_v2.as_str()));
}

fn bulk_torrents(prefix: u32, count: u32) -> Vec<Value> {
    (0..count)
        .map(|index| {
            let hash = format!("{prefix:08x}{index:032x}");
            qb_torrent(
                &hash,
                &format!("Bulk.{prefix}.{index}"),
                "/downloads",
                "",
                "",
                "uploading",
            )
        })
        .collect()
}

#[tokio::test]
async fn qb_live_list_truncates_only_above_limit_with_warning() {
    let app = TestApp::new("p4-live-truncation").await;
    let (admin, _) = app.bootstrap_admin("p4-live-truncation").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents = bulk_torrents(0x1000_0000, 10_001);
    }
    let overflow = app
        .request(
            Method::GET,
            "/api/v1/downloads?page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(overflow["total"], 10_000);
    let warnings = overflow["warnings"].as_array().expect("warnings");
    assert!(warnings.iter().any(|warning| {
        warning["downloader_id"] == json!(qb_id)
            && warning["code"] == json!("truncated")
            && warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("10000"))
    }));
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents.truncate(10_000);
    }
    let exact = app
        .request(
            Method::GET,
            "/api/v1/downloads?page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(exact["total"], 10_000);
    assert!(
        exact["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .all(|warning| warning["code"] != json!("truncated")),
        "exactly 10000 items must not warn"
    );
}

#[tokio::test]
async fn qb_live_list_warns_when_multiple_downloaders_merge_beyond_limit() {
    let app = TestApp::new("p4-live-merge-truncation").await;
    let (admin, _) = app.bootstrap_admin("p4-live-merge-truncation").await;
    for (name, prefix) in [("qb-a", 0x2000_0000), ("qb-b", 0x3000_0000)] {
        let qb = QbMock::new(QB_PASSWORD);
        let qb_addr = spawn_router(qb_router(qb.clone())).await;
        let created = create_downloader(
            &app,
            &admin.access_token,
            name,
            "qbittorrent",
            &format!("http://{qb_addr}"),
            QB_PASSWORD,
            true,
            true,
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents = bulk_torrents(prefix, 6_000);
    }
    let merged = app
        .request(
            Method::GET,
            "/api/v1/downloads?page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(merged["total"], 10_000);
    let warnings = merged["warnings"].as_array().expect("warnings");
    assert!(warnings.iter().any(|warning| {
        warning["downloader_id"] == json!(0)
            && warning["code"] == json!("truncated")
            && warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("10000"))
    }));
}

#[tokio::test]
async fn api_limit_and_tag_validation_happens_before_source_resolution() {
    let app = TestApp::new("p4-validation-order").await;
    let (admin, _) = app.bootstrap_admin("p4-validation-order").await;
    let over = i32::MAX as u64 + 1;
    let bad_limit = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "torrent_cache": "0123456789abcdef",
                "download_limit": over
            })),
        )
        .await;
    assert_eq!(
        bad_limit.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_limit.text()
    );
    let bad_tags = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "torrent_cache": "0123456789abcdef",
                "tags": ["a,b"]
            })),
        )
        .await;
    assert_eq!(
        bad_tags.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad_tags.text()
    );
}

#[tokio::test]
async fn hybrid_task_swaps_existing_alias_on_pause_and_deletes_via_alternate_hash() {
    let app = TestApp::new("p4-hybrid-alias-delete").await;
    let (admin, _) = app.bootstrap_admin("p4-hybrid-alias-delete").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "HybridAliasQb",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");

    let v1 = "aa".repeat(20);
    let v2_64 = format!("{}11223344556677889900aabb", "bb".repeat(20));
    let v2_40 = v2_64[..40].to_owned();
    {
        let mut inner = qb.inner.lock().expect("qb lock");
        inner.torrents.push(json!({
            "hash": v2_40,
            "infohash_v1": v1,
            "infohash_v2": v2_64,
            "name": "Hybrid.Show.S01E01",
            "state": "downloading",
            "progress": 0.5,
            "dlspeed": 1024,
            "upspeed": 0,
            "eta": 60,
            "size": 1024,
            "total_size": 1024,
            "save_path": "/downloads",
            "category": "",
            "tags": "",
            "ratio": 0.0,
            "dl_limit": -1,
            "up_limit": -1
        }));
    }
    app.state
        .download_tasks
        .upsert_owned(
            &omni_storage::NewDownloadTask {
                downloader_id: qb_id,
                user_id: admin.user["id"].as_i64().expect("admin id"),
                info_hash: v1.clone(),
                alternate_hash: Some(v2_40.clone()),
                title: "Hybrid Show".to_owned(),
                site_id: None,
                site_name: None,
                media_type: omni_core::MediaType::Tv,
                media_source: None,
                media_id: None,
                season: Some(1),
                episodes: Some("E01".to_owned()),
                save_path: Some("/downloads".to_owned()),
                category: None,
                tags: Vec::new(),
                size_bytes: 1024,
                status: omni_storage::DownloadStatus::Downloading,
            },
            false,
        )
        .await
        .expect("seed hybrid task");

    // 暂停时远端已迁到 v2_40，且本地 alternate_hash 恰好就是 v2_40：必须原子互换，不能报 409。
    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{qb_id}/{v1}/pause"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    let stored = app
        .state
        .download_tasks
        .get_by_key_or_alias(qb_id, &v1)
        .await
        .expect("stored")
        .expect("task exists");
    assert_eq!(stored.info_hash, v2_40);
    assert_eq!(stored.alternate_hash.as_deref(), Some(v1.as_str()));
    assert_eq!(stored.status, omni_storage::DownloadStatus::Paused);

    // 此时 DB 主键已是 v2_40、别名为 v1；通过别名 v1 删除必须成功且把 DB 标为 deleted（不能 404）。
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{qb_id}/{v1}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());
    assert!(qb.torrents().is_empty());
    let deleted = app
        .state
        .download_tasks
        .get_by_key_or_alias(qb_id, &v2_40)
        .await
        .expect("deleted lookup")
        .expect("task still tracked as deleted");
    assert_eq!(deleted.status, omni_storage::DownloadStatus::Deleted);
}

#[tokio::test]
async fn forged_btmh_magnet_cannot_delete_other_users_torrent_or_squat_alias() {
    let app = TestApp::new("p4-redteam-2a-3f").await;
    let (admin, _) = app.bootstrap_admin("p4-redteam-2a-3f").await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let _bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let bob = app.login("bob", BOB_PASSWORD).await;

    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "SharedQb46",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");

    // Red-Team 2.A: Alice 提交伪造 btmh（前 40 位等于 Bob 的真实 v1 种子）
    let attacker_v1 = "11".repeat(20);
    let victim_v1 = "22".repeat(20);
    let forged_v2 = format!("{victim_v1}{}", "3".repeat(24));
    let alice_sub = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btih:{attacker_v1}&xt=urn:btmh:1220{forged_v2}"),
                "title": "Alice.Forged"
            })),
        )
        .await;
    assert_eq!(
        alice_sub.status,
        StatusCode::CREATED,
        "{}",
        alice_sub.text()
    );
    let alice_row = app
        .state
        .download_tasks
        .get_by_key(qb_id, &attacker_v1)
        .await
        .expect("alice row")
        .expect("exists");
    assert!(
        alice_row.alternate_hash.is_none(),
        "unverified magnet xt must never be stored in alternate_hash"
    );

    // Bob 正常提交自己的 v1 种子（不应被 Alice 的伪造 btmh 占坑阻断）
    let bob_sub = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&bob.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btih:{victim_v1}"),
                "title": "Bob.Legit"
            })),
        )
        .await;
    assert_eq!(bob_sub.status, StatusCode::CREATED, "{}", bob_sub.text());
    assert_eq!(qb.torrents().len(), 2);

    // Alice 删除自己并勾选删文件：绝不能把 Bob 的种子一起删掉
    let del = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{qb_id}/{attacker_v1}?delete_files=true"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(del.status, StatusCode::NO_CONTENT, "{}", del.text());
    assert_eq!(
        qb.torrents().len(),
        1,
        "victim torrent must survive attacker's delete"
    );
    assert_eq!(qb.torrents()[0]["hash"], victim_v1);
}

#[tokio::test]
async fn legacy_comma_default_tags_work_while_explicit_comma_tags_remain_rejected() {
    let app = TestApp::new("p4-redteam-2b-legacy-tags").await;
    let (admin, _) = app.bootstrap_admin("p4-redteam-2b-legacy-tags").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "LegacyTagsQb",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");

    // 模拟升级前数据库已存的含逗号 default_tags
    let patch = omni_storage::DownloaderPatch {
        default_tags: Some(vec!["hd, zh".to_owned(), "zh".to_owned()]),
        ..Default::default()
    };
    app.state
        .downloaders
        .update(qb_id, &patch, false)
        .await
        .expect("update legacy tags")
        .expect("exists");

    // 不传 tags 时兼容旧 default_tags 并拆分成干净标签集合
    let hash_ok = "cc".repeat(20);
    let ok = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btih:{hash_ok}"),
                "title": "Legacy.Default.Tags"
            })),
        )
        .await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.text());
    assert_eq!(ok.json()["tags"], json!(["hd", "zh"]));

    // 显式提交含逗号的新标签仍必须拒绝（422）
    let hash_bad = "dd".repeat(20);
    let bad = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btih:{hash_bad}"),
                "tags": ["hd,zh"]
            })),
        )
        .await;
    assert_eq!(
        bad.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad.text()
    );
}

#[tokio::test]
async fn non_superuser_cannot_trigger_retry_auth_on_live_downloads() {
    let app = TestApp::new("p4-redteam-41-retry-auth").await;
    let (admin, _) = app.bootstrap_admin("p4-redteam-41-retry-auth").await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "AuthGuardQb",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        "wrong-password",
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());

    // 先触发一次默认查询让密码被拒绝，随后把远端密码改回以检验是否尝试重登
    let first = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let first_json = first.json();
    assert_eq!(first_json["warnings"][0]["code"], "login_rejected");
    qb.inner.lock().expect("qb lock").password = "wrong-password".to_owned();

    // 普通用户尝试带 retry_auth=true 必须被 403 拒绝且不能触发登录
    let denied = app
        .request(
            Method::GET,
            "/api/v1/downloads?retry_auth=true",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.text());
    assert_eq!(qb.logins(), 0, "non-superuser must not trigger extra login");

    // 管理员带 retry_auth=true 才能清标记并登录恢复
    let recovered = app
        .request(
            Method::GET,
            "/api/v1/downloads?retry_auth=true",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(recovered.status, StatusCode::OK, "{}", recovered.text());
    assert_eq!(qb.logins(), 1, "superuser retry_auth=true must recover");
}

#[tokio::test]
async fn superuser_invalid_media_pairing_does_not_clear_rejected_credentials() {
    // Red-Team 3.1: 超管提交非法请求（media_source 未配对 media_id）返回 422 且不得清凭据拒绝标记。
    let app = TestApp::new("p4-redteam-31-invalid-submit").await;
    let (admin, _) = app.bootstrap_admin("p4-redteam-31-invalid-submit").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "InvalidSubmitQb",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        "wrong-password",
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let record = app
        .state
        .downloaders
        .get_by_id(qb_id)
        .await
        .expect("lookup")
        .expect("exists");

    // 先触发凭据拒绝
    let first = app
        .request(
            Method::GET,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert!(
        app.state
            .http
            .downloader_controls()
            .state(&record)
            .credentials_rejected()
    );

    // 超管提交无效配对参数 → 422，标记必须保持 rejected
    let invalid = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enclosure": format!("magnet:?xt=urn:btih:{}", "ee".repeat(20)),
                "media_source": "tmdb"
            })),
        )
        .await;
    assert_eq!(
        invalid.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        invalid.text()
    );
    assert!(
        app.state
            .http
            .downloader_controls()
            .state(&record)
            .credentials_rejected(),
        "invalid submit must not clear credentials_rejected"
    );
}

#[tokio::test]
async fn transmission_rejects_seeding_time_limit_on_create_and_update_without_remote_calls() {
    let app = TestApp::new("p4-tr-seeding-reject").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-seeding-reject").await;
    let tr = TrMock::new();
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");
    let hash = "55".repeat(20);
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let record = app
        .state
        .downloaders
        .get_by_id(tr_id)
        .await
        .expect("db read")
        .expect("record");
    let controls = app.state.http.downloader_controls();

    for limit in [0_u64, 60] {
        controls.state(&record).mark_credentials_rejected();
        let response = app
            .request(
                Method::POST,
                "/api/v1/downloads",
                Auth::Bearer(&admin.access_token),
                Some(&json!({
                    "downloader_id": tr_id,
                    "enclosure": magnet,
                    "title": "Reject.Me",
                    "seeding_time_limit": limit
                })),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text()
        );
        let body = response.json();
        assert_eq!(
            body["details"][0]["location"],
            json!(["body", "seeding_time_limit"]),
            "{body}"
        );
        assert!(
            body["details"][0]["message"]
                .as_str()
                .is_some_and(|message| message.contains("Transmission 不支持")),
            "{body}"
        );
        assert!(
            tr.calls().is_empty(),
            "rejected create must not call remote"
        );
        assert!(
            controls.state(&record).credentials_rejected(),
            "rejected create must not clear credentials_rejected"
        );
        let history = app
            .request(
                Method::GET,
                "/api/v1/downloads/history",
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await
            .json();
        assert_eq!(
            history["total"], 0,
            "rejected create must not write task row"
        );
    }

    let allowed = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "downloader_id": tr_id,
                "enclosure": magnet,
                "title": "Allowed.Task"
            })),
        )
        .await;
    assert_eq!(allowed.status, StatusCode::CREATED, "{}", allowed.text());
    let calls_before = tr.calls().len();
    assert!(calls_before > 0);
    for limit in [0_u64, 30] {
        controls.state(&record).mark_credentials_rejected();
        let response = app
            .request(
                Method::PATCH,
                &format!("/api/v1/downloads/{tr_id}/{hash}"),
                Auth::Bearer(&admin.access_token),
                Some(&json!({"seeding_time_limit": limit})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text()
        );
        let body = response.json();
        assert_eq!(
            body["details"][0]["location"],
            json!(["body", "seeding_time_limit"]),
            "{body}"
        );
        assert_eq!(
            tr.calls().len(),
            calls_before,
            "rejected update must not call remote"
        );
        assert!(
            controls.state(&record).credentials_rejected(),
            "rejected update must not clear credentials_rejected"
        );
    }
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(history["total"], 1);
    assert!(history["items"][0]["seeding_time_limit"].is_null());
}

#[tokio::test]
async fn transmission_api_exposes_limit_blocked_fields() {
    let app = TestApp::new("p4-tr-blocked-json").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-blocked-json").await;
    let tr = TrMock::new();
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let h1 = "66".repeat(20);
    let h2 = "77".repeat(20);
    {
        let mut inner = tr.inner.lock().expect("tr lock");
        inner.torrents.push(json!({
            "id": 1,
            "hashString": h1,
            "name": "Blocked",
            "status": 4,
            "percentDone": 0.5,
            "rateDownload": 0,
            "rateUpload": 0,
            "eta": -1,
            "totalSize": 100,
            "downloadDir": "/downloads",
            "labels": [],
            "uploadRatio": 0.5,
            "error": 0,
            "errorString": "",
            "downloadLimited": true,
            "downloadLimit": 0,
            "uploadLimited": true,
            "uploadLimit": 0
        }));
        inner.torrents.push(json!({
            "id": 2,
            "hashString": h2,
            "name": "Unlimited",
            "status": 4,
            "percentDone": 0.5,
            "rateDownload": 0,
            "rateUpload": 0,
            "eta": -1,
            "totalSize": 100,
            "downloadDir": "/downloads",
            "labels": [],
            "uploadRatio": 0.5,
            "error": 0,
            "errorString": "",
            "downloadLimited": false,
            "downloadLimit": 0,
            "uploadLimited": false,
            "uploadLimit": 0
        }));
    }
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");
    let live = app
        .request(
            Method::GET,
            &format!("/api/v1/downloads?downloader_id={tr_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    let live = live.json();
    assert_eq!(live["total"], 2, "{live}");
    let items = live["items"].as_array().expect("items");
    let blocked = items
        .iter()
        .find(|item| item["info_hash"] == json!(h1))
        .expect("blocked item");
    assert!(blocked["download_limit"].is_null(), "{blocked}");
    assert_eq!(blocked["download_limit_blocked"], json!(true), "{blocked}");
    assert!(blocked["upload_limit"].is_null(), "{blocked}");
    assert_eq!(blocked["upload_limit_blocked"], json!(true), "{blocked}");
    let unlimited = items
        .iter()
        .find(|item| item["info_hash"] == json!(h2))
        .expect("unlimited item");
    assert!(unlimited["download_limit"].is_null(), "{unlimited}");
    assert_eq!(
        unlimited["download_limit_blocked"],
        json!(false),
        "{unlimited}"
    );
    assert!(unlimited["upload_limit"].is_null(), "{unlimited}");
    assert_eq!(
        unlimited["upload_limit_blocked"],
        json!(false),
        "{unlimited}"
    );
}

#[tokio::test]
async fn transmission_live_list_reports_response_too_large_warning_code() {
    let app = TestApp::new("p4-tr-too-large").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-too-large").await;
    async fn oversized_rpc() -> Response {
        let name = "a".repeat(33 * 1024 * 1024);
        let body = format!(
            "{{\"result\":\"success\",\"arguments\":{{\"torrents\":[{{\"id\":1,\"hashString\":\"{}\",\"name\":\"{}\"}}]}}}}",
            "11".repeat(20),
            name
        );
        (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body).into_response()
    }
    let router = Router::new().route("/transmission/rpc", post(oversized_rpc));
    let tr_addr = spawn_router(router).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-huge",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");
    let live = app
        .request(
            Method::GET,
            &format!("/api/v1/downloads?downloader_id={tr_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.text());
    let live = live.json();
    assert_eq!(live["total"], 0, "{live}");
    let warnings = live["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().any(|warning| {
            warning["downloader_id"] == json!(tr_id)
                && warning["code"] == json!("response_too_large")
        }),
        "warnings: {warnings:?}"
    );
}

#[tokio::test]
async fn transmission_server_control_actions_use_targeted_get_and_ids() {
    let app = TestApp::new("p4-tr-targeted").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-targeted").await;
    let tr = TrMock::new();
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");
    let hash = "88".repeat(20);
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let submitted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "downloader_id": tr_id,
                "enclosure": magnet,
                "title": "Targeted.Task"
            })),
        )
        .await;
    assert_eq!(
        submitted.status,
        StatusCode::CREATED,
        "{}",
        submitted.text()
    );

    let pause = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{hash}/pause"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(pause.status, StatusCode::NO_CONTENT, "{}", pause.text());
    let resume = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{hash}/resume"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(resume.status, StatusCode::NO_CONTENT, "{}", resume.text());
    let update = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{tr_id}/{hash}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "tags": ["hd"],
                "download_limit": 2048,
                "save_path": "/downloads/moved",
                "ratio_limit": 2.0
            })),
        )
        .await;
    assert_eq!(update.status, StatusCode::OK, "{}", update.text());
    let delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/downloads/{tr_id}/{hash}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT, "{}", delete.text());

    let calls = tr.calls();
    assert!(
        calls
            .iter()
            .any(|call| call["method"] == json!("torrent-stop"))
    );
    assert!(
        calls
            .iter()
            .any(|call| call["method"] == json!("torrent-start"))
    );
    assert!(
        calls
            .iter()
            .any(|call| call["method"] == json!("torrent-set"))
    );
    assert!(
        calls
            .iter()
            .any(|call| call["method"] == json!("torrent-remove"))
    );
    for call in &calls {
        let method = call["method"].as_str().unwrap_or("");
        let arguments = &call["arguments"];
        if method == "torrent-get" {
            assert_eq!(
                arguments.get("ids"),
                Some(&json!([hash])),
                "torrent-get must always be targeted: {call}"
            );
        } else if matches!(
            method,
            "torrent-stop"
                | "torrent-start"
                | "torrent-set"
                | "torrent-set-location"
                | "torrent-remove"
        ) {
            assert_eq!(
                arguments.get("ids"),
                Some(&json!([hash])),
                "{method} must use normalized hash id: {call}"
            );
        }
    }

    let before = tr.calls().len();
    let missing = "99".repeat(20);
    let missing_response = app
        .request(
            Method::POST,
            &format!("/api/v1/downloads/{tr_id}/{missing}/pause"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        missing_response.status,
        StatusCode::NOT_FOUND,
        "{}",
        missing_response.text()
    );
    assert_eq!(
        tr.calls().len(),
        before,
        "unknown local task must fail before any remote call"
    );
}

#[tokio::test]
async fn qbittorrent_still_accepts_seeding_time_limit_on_create_and_update() {
    let app = TestApp::new("p4-qb-seeding-ok").await;
    let (admin, _) = app.bootstrap_admin("p4-qb-seeding-ok").await;
    let qb = QbMock::new(QB_PASSWORD);
    let qb_addr = spawn_router(qb_router(qb.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "qb-main",
        "qbittorrent",
        &format!("http://{qb_addr}"),
        QB_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let qb_id = created.json()["id"].as_i64().expect("qb id");
    let hash = "ab".repeat(20);
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let submitted = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "downloader_id": qb_id,
                "enclosure": magnet,
                "title": "QB.Seeding",
                "seeding_time_limit": 60
            })),
        )
        .await;
    assert_eq!(
        submitted.status,
        StatusCode::CREATED,
        "{}",
        submitted.text()
    );
    let update = app
        .request(
            Method::PATCH,
            &format!("/api/v1/downloads/{qb_id}/{hash}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"seeding_time_limit": 30})),
        )
        .await;
    assert_eq!(update.status, StatusCode::OK, "{}", update.text());
    assert_eq!(update.json()["info_hash"], json!(hash));
}

#[tokio::test]
async fn transmission_seeding_limit_rejected_before_http_torrent_fetch() {
    let app = TestApp::new("p4-tr-seeding-before-fetch").await;
    let (admin, _) = app.bootstrap_admin("p4-tr-seeding-before-fetch").await;
    let tr = TrMock::new();
    let tr_addr = spawn_router(tr_router(tr.clone())).await;
    let created = create_downloader(
        &app,
        &admin.access_token,
        "tr-main",
        "transmission",
        &format!("http://{tr_addr}"),
        TR_PASSWORD,
        true,
        true,
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let tr_id = created.json()["id"].as_i64().expect("tr id");

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_h = Arc::clone(&hits);
    let payload = torrent_bytes("Must.Not.Fetch");
    let torrent_addr = spawn_router(Router::new().route(
        "/x.torrent",
        get(move || {
            let hits = Arc::clone(&hits_h);
            let payload = payload.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/x-bittorrent")],
                    payload,
                )
                    .into_response()
            }
        }),
    ))
    .await;
    let site_id = create_site(
        &app,
        &admin.access_token,
        "FetchPT",
        torrent_addr,
        None,
        true,
    )
    .await;

    let response = app
        .request(
            Method::POST,
            "/api/v1/downloads",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "downloader_id": tr_id,
                "enclosure": format!("http://{torrent_addr}/x.torrent"),
                "site_id": site_id,
                "title": "Reject.Before.Fetch",
                "seeding_time_limit": 60
            })),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text()
    );
    let body = response.json();
    assert_eq!(
        body["details"][0]["location"],
        json!(["body", "seeding_time_limit"]),
        "{body}"
    );
    assert!(
        body["details"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Transmission 不支持")),
        "{body}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "rejected request must not fetch .torrent"
    );
    assert!(
        tr.calls().is_empty(),
        "rejected request must not call downloader RPC"
    );
    let history = app
        .request(
            Method::GET,
            "/api/v1/downloads/history",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(
        history["total"], 0,
        "rejected create must not write task row"
    );
}
