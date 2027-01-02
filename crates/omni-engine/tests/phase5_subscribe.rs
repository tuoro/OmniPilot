//! Phase 5 订阅服务集成测试：RSS 站点 + qBittorrent + Emby mock 全链路。

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{Harness, magnet, spawn_router};
use omni_clients::ScraperConfig;
use omni_core::{Event, MediaType};
use omni_engine::{SubmitDownloadInput, SubscribeError, SubscriptionScheduler};
use omni_storage::{
    DownloadStatus, DownloaderKind, MediaServerKind, NewDownloadTask, NewDownloader,
    NewMediaServer, NewPriorityProfile, NewSite, NewSubscription, PriorityProfilePatch, SitePatch,
    StorageError, SubscriptionPatch, SubscriptionStatus, UserPatch,
};
use serde_json::{Value, json};

const HASH_E1_1080: &str = "1111111111111111111111111111111111111111";
const HASH_E1_720: &str = "2222222222222222222222222222222222222222";
const HASH_E2_1080: &str = "3333333333333333333333333333333333333333";
const HASH_MOVIE: &str = "4444444444444444444444444444444444444444";
const HASH_OFFSET: &str = "5555555555555555555555555555555555555555";
const HASH_E3_1080: &str = "6666666666666666666666666666666666666666";

/// 跳过下载提交等其它事件，取指定类型的事件（最多消费 20 条，防止死循环）。
fn take_event(events: &mut tokio::sync::broadcast::Receiver<Event>, kind: &str) -> Event {
    for _ in 0..20 {
        let event = events.try_recv().expect("expected event");
        if event.event_type.as_str() == kind {
            return event;
        }
    }
    panic!("event {kind} not found");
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
// RSS mock 站点
// ---------------------------------------------------------------------------

struct FeedItem {
    title: &'static str,
    hash: &'static str,
    seeders: u32,
    size: u64,
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn feed_xml(items: &[FeedItem]) -> String {
    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Mock</title><link>http://mock.local/</link><description>mock</description>",
    );
    for item in items {
        let link = magnet(item.hash, "Mock");
        body.push_str(&format!(
            "<item><title>{}</title><description>{}</description><link>http://mock.local/details/{}</link><guid>http://mock.local/details/{}</guid><enclosure url=\"{}\" length=\"{}\" type=\"application/x-bittorrent\"/><pubDate>2024-01-01 00:00:00</pubDate><seeders>{}</seeders><peers>1</peers><grabs>2</grabs></item>",
            xml_escape(item.title),
            xml_escape(item.title),
            item.hash,
            item.hash,
            xml_escape(&link),
            item.size,
            item.seeders
        ));
    }
    body.push_str("</channel></rss>");
    body
}

async fn spawn_feed(items: Vec<FeedItem>) -> SocketAddr {
    let feed = feed_xml(&items);
    let router = Router::new()
        .route(
            "/feed.xml",
            get(move || {
                let feed = feed.clone();
                async move {
                    (
                        [("content-type", "application/rss+xml; charset=utf-8")],
                        feed,
                    )
                }
            }),
        )
        .route("/", get(|| async { "<html><body>ok</body></html>" }));
    spawn_router(router).await
}

async fn spawn_feed_gated(
    items: Vec<FeedItem>,
    hits: Arc<AtomicUsize>,
    gate: Arc<tokio::sync::Notify>,
) -> SocketAddr {
    let feed = feed_xml(&items);
    let router = Router::new().route(
        "/feed.xml",
        get(move || {
            let feed = feed.clone();
            let hits = Arc::clone(&hits);
            let gate = Arc::clone(&gate);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                gate.notified().await;
                (
                    [("content-type", "application/rss+xml; charset=utf-8")],
                    feed,
                )
            }
        }),
    );
    spawn_router(router).await
}

async fn add_site(harness: &Harness, name: &str, addr: SocketAddr) -> i64 {
    let url = format!("http://{addr}");
    harness
        .sites
        .create(&NewSite {
            name: name.to_owned(),
            domain: format!("{}.test", name.to_lowercase()),
            url: url.clone(),
            priority: 1,
            rss: Some(format!("{url}/feed.xml")),
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note: None,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 5,
            is_active: true,
        })
        .await
        .expect("site creates")
        .id
}

// ---------------------------------------------------------------------------
// qBittorrent mock
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct QbMock {
    inner: Arc<Mutex<QbInner>>,
    add_gate: Option<Arc<tokio::sync::Notify>>,
    add_started: Arc<AtomicUsize>,
}

struct QbInner {
    password: String,
    sid: String,
    torrents: Vec<Value>,
    added: Vec<String>,
}

impl QbMock {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(QbInner {
                password: "{{SECRET_8n4pe5mg}}".to_owned(),
                sid: "sid".to_owned(),
                torrents: Vec::new(),
                added: Vec::new(),
            })),
            add_gate: None,
            add_started: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn with_gate(gate: Arc<tokio::sync::Notify>) -> Self {
        let mut mock = Self::new();
        mock.add_gate = Some(gate);
        mock
    }

    fn add_started(&self) -> usize {
        self.add_started.load(Ordering::SeqCst)
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let inner = self.inner.lock().expect("qb lock");
        headers
            .get(COOKIE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value == format!("SID={}", inner.sid))
    }

    fn add_requests(&self) -> usize {
        self.inner.lock().expect("qb lock").added.len()
    }

    fn added(&self) -> Vec<String> {
        self.inner.lock().expect("qb lock").added.clone()
    }
}

fn qb_torrent(hash: &str, name: &str) -> Value {
    json!({
        "hash": hash,
        "name": name,
        "state": "downloading",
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

async fn spawn_qb_mock() -> (SocketAddr, QbMock) {
    spawn_qb_mock_with(QbMock::new()).await
}

async fn spawn_qb_mock_with_gate(gate: Arc<tokio::sync::Notify>) -> (SocketAddr, QbMock) {
    spawn_qb_mock_with(QbMock::with_gate(gate)).await
}

async fn spawn_qb_mock_with(mock: QbMock) -> (SocketAddr, QbMock) {
    let router = Router::new()
        .route("/api/v2/auth/login", post(qb_login))
        .route("/api/v2/app/version", get(qb_version))
        .route("/api/v2/torrents/add", post(qb_add))
        .route("/api/v2/torrents/info", get(qb_info))
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn qb_login(State(mock): State<QbMock>, body: Bytes) -> Response {
    let form = form_map(&body);
    let inner = mock.inner.lock().expect("qb lock");
    let ok = form.get("username").map(String::as_str) == Some("admin")
        && form.get("password").map(String::as_str) == Some(inner.password.as_str());
    if !ok {
        return (StatusCode::FORBIDDEN, "Fails.").into_response();
    }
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
    mock.add_started.fetch_add(1, Ordering::SeqCst);
    if let Some(gate) = &mock.add_gate {
        gate.notified().await;
    }
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let (link, name) = if content_type.starts_with("multipart/form-data") {
        let urls = multipart_field(&body, "urls")
            .map(|value| String::from_utf8_lossy(&value).into_owned())
            .unwrap_or_default();
        let name = multipart_field(&body, "name")
            .map(|value| String::from_utf8_lossy(&value).into_owned())
            .unwrap_or_else(|| "Uploaded".to_owned());
        (urls, name)
    } else {
        let form = form_map(&body);
        let link = form.get("urls").cloned().unwrap_or_default();
        let name = link
            .split("dn=")
            .nth(1)
            .map(|value| value.split('&').next().unwrap_or(value).to_owned())
            .unwrap_or_else(|| "Magnet Title".to_owned());
        (link, name)
    };
    let hash = omni_clients::parse_magnet_infohash(&link).unwrap_or_default();
    let mut inner = mock.inner.lock().expect("qb lock");
    inner.added.push(link);
    if !inner
        .torrents
        .iter()
        .any(|item| item["hash"].as_str() == Some(hash.as_str()))
    {
        inner.torrents.push(qb_torrent(&hash, &name));
    }
    (StatusCode::OK, "Ok.").into_response()
}

async fn qb_info(State(mock): State<QbMock>, headers: HeaderMap, uri: Uri) -> Response {
    if !mock.authorized(&headers) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let torrents = mock.inner.lock().expect("qb lock").torrents.clone();
    let hashes = uri.query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "hashes")
            .map(|(_, value)| value.into_owned())
    });
    let torrents = match hashes {
        Some(raw) => {
            let wanted: Vec<String> = raw
                .split('|')
                .map(|hash| hash.trim().to_ascii_lowercase())
                .filter(|hash| !hash.is_empty())
                .collect();
            torrents
                .into_iter()
                .filter(|item| {
                    let item_hash = item["hash"].as_str().unwrap_or("").to_ascii_lowercase();
                    wanted.iter().any(|hash| hash == &item_hash)
                })
                .collect()
        }
        None => torrents,
    };
    (StatusCode::OK, Json(Value::Array(torrents))).into_response()
}

// ---------------------------------------------------------------------------
// Emby mock
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct EmbyMock {
    items: Arc<Mutex<Vec<Value>>>,
    episodes: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    item_requests: Arc<AtomicUsize>,
    episode_requests: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
}

impl EmbyMock {
    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }
}

async fn spawn_emby_mock(items: Vec<Value>) -> (SocketAddr, EmbyMock) {
    spawn_emby_mock_with_episodes(items, HashMap::new()).await
}

async fn spawn_emby_mock_with_episodes(
    items: Vec<Value>,
    episodes: HashMap<String, Vec<Value>>,
) -> (SocketAddr, EmbyMock) {
    let mock = EmbyMock {
        items: Arc::new(Mutex::new(items)),
        episodes: Arc::new(Mutex::new(episodes)),
        item_requests: Arc::new(AtomicUsize::new(0)),
        episode_requests: Arc::new(AtomicUsize::new(0)),
        fail: Arc::new(AtomicBool::new(false)),
    };
    let router = Router::new()
        .route("/Items", get(emby_items))
        .route("/Shows/{id}/Episodes", get(emby_episodes))
        .route(
            "/System/Info",
            get(|| async { Json(json!({"ServerName":"Mock Emby","Version":"4.8.0"})) }),
        )
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn emby_items(State(mock): State<EmbyMock>) -> Response {
    mock.item_requests.fetch_add(1, Ordering::SeqCst);
    if mock.fail.load(Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "offline").into_response();
    }
    let items = mock.items.lock().expect("emby lock").clone();
    Json(json!({ "Items": items })).into_response()
}

async fn emby_episodes(State(mock): State<EmbyMock>, Path(id): Path<String>) -> Response {
    mock.episode_requests.fetch_add(1, Ordering::SeqCst);
    if mock.fail.load(Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "offline").into_response();
    }
    let episodes = mock
        .episodes
        .lock()
        .expect("emby episodes lock")
        .get(&id)
        .cloned()
        .unwrap_or_default();
    Json(json!({ "Items": episodes })).into_response()
}

// ---------------------------------------------------------------------------
// Plex mock
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct PlexMock {
    library: Arc<Mutex<Vec<Value>>>,
    leaves: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    fail: Arc<AtomicBool>,
}

async fn spawn_plex_mock(
    library: Vec<Value>,
    leaves: HashMap<String, Vec<Value>>,
) -> (SocketAddr, PlexMock) {
    let mock = PlexMock {
        library: Arc::new(Mutex::new(library)),
        leaves: Arc::new(Mutex::new(leaves)),
        fail: Arc::new(AtomicBool::new(false)),
    };
    let router = Router::new()
        .route("/library/all", get(plex_library))
        .route("/library/metadata/{id}/children", get(plex_children))
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn plex_library(State(mock): State<PlexMock>) -> Response {
    if mock.fail.load(Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "offline").into_response();
    }
    let library = mock.library.lock().expect("plex library lock").clone();
    Json(json!({ "MediaContainer": { "Metadata": library } })).into_response()
}

async fn plex_children(State(mock): State<PlexMock>, Path(id): Path<String>) -> Response {
    if mock.fail.load(Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "offline").into_response();
    }
    let metadata = if id == "42" {
        vec![
            json!({"type": "season", "index": 1, "ratingKey": "4201"}),
            json!({"type": "season", "index": 2, "ratingKey": "4202"}),
        ]
    } else {
        mock.leaves
            .lock()
            .expect("plex leaves lock")
            .get("42")
            .cloned()
            .unwrap_or_default()
    };
    Json(json!({ "MediaContainer": { "Metadata": metadata } })).into_response()
}

fn emby_episode(season: i64, index: i64) -> Value {
    json!({
        "Type": "Episode",
        "IndexNumber": index,
        "ParentIndexNumber": season,
        "LocationType": "FileSystem"
    })
}

fn emby_range_episode(season: i64, index: i64, end: i64) -> Value {
    json!({
        "Type": "Episode",
        "IndexNumber": index,
        "IndexNumberEnd": end,
        "ParentIndexNumber": season,
        "LocationType": "FileSystem"
    })
}

fn emby_virtual_episode(season: i64, index: i64) -> Value {
    json!({
        "Type": "Episode",
        "IndexNumber": index,
        "ParentIndexNumber": season,
        "LocationType": "Virtual"
    })
}

fn tv_feed(episodes: &[u32]) -> Vec<FeedItem> {
    episodes
        .iter()
        .map(|episode| match episode {
            1 => FeedItem {
                title: "Show Name S02E01 1080p WEB-DL",
                hash: HASH_E1_1080,
                seeders: 100,
                size: 2_000_000_000,
            },
            2 => FeedItem {
                title: "Show Name S02E02 1080p WEB-DL",
                hash: HASH_E2_1080,
                seeders: 50,
                size: 2_100_000_000,
            },
            3 => FeedItem {
                title: "Show Name S02E03 1080p WEB-DL",
                hash: HASH_E3_1080,
                seeders: 50,
                size: 2_200_000_000,
            },
            other => panic!("unsupported episode {other}"),
        })
        .collect()
}

async fn add_qb_downloader(harness: &Harness, addr: SocketAddr) -> i64 {
    harness
        .downloaders
        .create(&NewDownloader {
            name: "qb".to_owned(),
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
        .id
}

fn tv_subscription(user_id: i64, downloader_id: i64, site_id: i64) -> NewSubscription {
    NewSubscription {
        user_id,
        title: "Show Name".to_owned(),
        media_type: MediaType::Tv,
        media_source: "tmdb".to_owned(),
        media_id: "999".to_owned(),
        year: Some(2024),
        season: Some(2),
        episode_offset: 0,
        total_episodes: Some(2),
        downloaded_episodes: Vec::new(),
        quality_filter: None,
        resolution_filter: None,
        site_ids: vec![site_id],
        downloader_id: Some(downloader_id),
        save_path: Some("/downloads".to_owned()),
        status: SubscriptionStatus::Active,
        check_interval_secs: 300,
        next_check_at: None,
        priority_profile_id: None,
    }
}

fn feed_items() -> Vec<FeedItem> {
    vec![
        FeedItem {
            title: "Show Name S02E01 1080p WEB-DL",
            hash: HASH_E1_1080,
            seeders: 100,
            size: 2_000_000_000,
        },
        FeedItem {
            title: "Show Name S02E01 720p WEB-DL",
            hash: HASH_E1_720,
            seeders: 200,
            size: 1_000_000_000,
        },
        FeedItem {
            title: "Show Name S02E02 1080p WEB-DL",
            hash: HASH_E2_1080,
            seeders: 50,
            size: 2_100_000_000,
        },
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_submit_never_clears_rejected_login_but_manual_submit_does() {
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("rejected-submit", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "TvSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let downloader = harness
        .downloaders
        .get_by_id(downloader_id)
        .await
        .expect("lookup")
        .expect("downloader");
    let controls = harness.http.downloader_controls();
    controls.state(&downloader).mark_credentials_rejected();

    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("subscription check");
    assert!(!result.submitted, "{result:?}");
    assert_eq!(qb.add_requests(), 0, "background must not log in or add");
    assert!(
        controls.state(&downloader).credentials_rejected(),
        "background submit must keep the rejected marker"
    );

    let submission = harness
        .downloads
        .submit_download(
            &admin,
            SubmitDownloadInput {
                enclosure: Some(magnet(HASH_E1_1080, "Manual.Retry")),
                downloader_id: Some(downloader_id),
                title: Some("Manual.Retry".to_owned()),
                ..SubmitDownloadInput::default()
            },
        )
        .await
        .expect("manual submit clears marker and logs in");
    assert_eq!(submission.task.info_hash, HASH_E1_1080);
    assert!(
        !controls.state(&downloader).credentials_rejected(),
        "manual submit must clear the rejected marker"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tv_subscription_submits_each_episode_once_and_completes() {
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("tv-sub", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "TvSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let mut events = harness.events.subscribe();

    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    assert_eq!(record.status, SubscriptionStatus::Active);
    assert_eq!(record.user_id, admin.id);

    // 第一次：推 E01 1080p（高画质优先于高做种 720p），保持 active。
    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(first.checked, "{first:?}");
    assert!(first.submitted, "{first:?}");
    assert!(!first.library_hit);
    assert!(!first.completed, "{first:?}");
    assert_eq!(first.new_episodes, vec![1]);
    assert_eq!(first.subscription.downloaded_episodes, vec![1]);
    assert_eq!(first.subscription.status, SubscriptionStatus::Active);
    assert_eq!(first.message, "submitted");
    let title = first.torrent_title.clone().unwrap_or_default();
    assert!(
        title.contains("S02E01") && title.contains("1080p"),
        "title: {title}"
    );
    assert_eq!(first.info_hash.as_deref(), Some(HASH_E1_1080));
    assert_eq!(qb.add_requests(), 1);
    let added = qb.added();
    assert!(added[0].contains(HASH_E1_1080));
    let event = take_event(&mut events, "subscription_checked");
    assert_eq!(event.data["subscription_id"], record.id);

    // 第二次：E01 已下载，只推 E02 并完成。
    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("second check");
    assert!(second.checked && second.submitted, "{second:?}");
    assert!(second.completed, "{second:?}");
    assert_eq!(second.new_episodes, vec![2]);
    assert_eq!(second.subscription.downloaded_episodes, vec![1, 2]);
    assert_eq!(second.subscription.status, SubscriptionStatus::Completed);
    assert_eq!(second.info_hash.as_deref(), Some(HASH_E2_1080));
    assert_eq!(qb.add_requests(), 2);
    let event = take_event(&mut events, "subscription_checked");
    assert_eq!(event.data["completed"], true);
    assert_eq!(event.data["submitted"], true);
    // 清空其余事件后，第三次检查不应发布任何事件。
    while events.try_recv().is_ok() {}

    // 第三次：已完成订阅不再检查、不再推种。
    let third = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("third check");
    assert!(!third.checked, "{third:?}");
    assert!(!third.submitted);
    assert!(third.completed);
    assert_eq!(third.message, "already_completed");
    assert_eq!(qb.add_requests(), 2);
    assert!(events.try_recv().is_err());
    // Completed 为不可逆终态：pause 与 resume 均返回 Conflict。
    assert!(matches!(
        harness.subscription_service.pause(&admin, record.id).await,
        Err(SubscribeError::Conflict(_))
    ));
    assert!(matches!(
        harness.subscription_service.resume(&admin, record.id).await,
        Err(SubscribeError::Conflict(_))
    ));
    let still_completed = harness
        .subscription_service
        .get(&admin, record.id)
        .await
        .expect("still visible");
    assert_eq!(still_completed.status, SubscriptionStatus::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_history_completes_tv_without_search_but_not_movie() {
    let feed_addr = spawn_feed(Vec::new()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("history-complete", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "EmptySite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;

    let mut tv = tv_subscription(admin.id, downloader_id, site_id);
    tv.total_episodes = Some(2);
    tv.downloaded_episodes = vec![1, 2];
    let tv = harness
        .subscription_service
        .create(&admin, tv)
        .await
        .expect("tv creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, tv.id)
        .await
        .expect("tv check");
    assert!(result.checked, "{result:?}");
    assert!(!result.submitted, "{result:?}");
    assert!(result.completed, "{result:?}");
    assert_eq!(result.message, "episodes_complete");
    assert_eq!(result.subscription.status, SubscriptionStatus::Completed);
    assert_eq!(result.subscription.downloaded_episodes, vec![1, 2]);
    assert_eq!(qb.add_requests(), 0);

    let mut shifted = tv_subscription(admin.id, downloader_id, site_id);
    shifted.media_id = "998".to_owned();
    shifted.episode_offset = 12;
    shifted.total_episodes = Some(24);
    shifted.downloaded_episodes = (13..=24).collect();
    let shifted = harness
        .subscription_service
        .create(&admin, shifted)
        .await
        .expect("shifted tv creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, shifted.id)
        .await
        .expect("shifted tv check");
    assert!(result.checked, "{result:?}");
    assert!(result.completed, "{result:?}");
    assert_eq!(result.message, "episodes_complete");
    assert_eq!(
        result.subscription.downloaded_episodes,
        (13..=24).collect::<Vec<_>>()
    );
    assert_eq!(qb.add_requests(), 0);

    let mut movie = tv_subscription(admin.id, downloader_id, site_id);
    movie.title = "No Such Movie".to_owned();
    movie.media_type = MediaType::Movie;
    movie.media_id = "555".to_owned();
    movie.season = None;
    movie.total_episodes = None;
    movie.downloaded_episodes = Vec::new();
    let movie = harness
        .subscription_service
        .create(&admin, movie)
        .await
        .expect("movie creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, movie.id)
        .await
        .expect("movie check");
    assert!(result.checked, "{result:?}");
    assert!(!result.submitted, "{result:?}");
    assert!(
        !result.completed,
        "movie without candidates must stay active: {result:?}"
    );
    assert_eq!(result.message, "no_candidates");
    assert_eq!(result.subscription.status, SubscriptionStatus::Active);
    assert_eq!(qb.add_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn season_change_with_empty_history_searches_new_season() {
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("season-change", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "SeasonSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;

    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.season = Some(1);
    input.total_episodes = Some(2);
    input.downloaded_episodes = vec![1, 2];
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");

    let error = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                season: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("season change with history must require downloaded_episodes");
    assert!(
        matches!(error, SubscribeError::Storage(StorageError::InvalidData(_))),
        "{error:?}"
    );
    let unchanged = harness
        .subscription_service
        .get(&admin, record.id)
        .await
        .expect("get");
    assert_eq!(unchanged.season, Some(1));
    assert_eq!(unchanged.downloaded_episodes, vec![1, 2]);

    let updated = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                season: Some(Some(2)),
                downloaded_episodes: Some(Vec::new()),
                total_episodes: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("season change with empty history");
    assert_eq!(updated.season, Some(2));
    assert!(updated.downloaded_episodes.is_empty());
    assert_eq!(updated.status, SubscriptionStatus::Active);

    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked, "{result:?}");
    assert!(result.submitted, "{result:?}");
    assert!(!result.completed, "{result:?}");
    assert_eq!(result.new_episodes, vec![1]);
    assert_eq!(result.subscription.downloaded_episodes, vec![1]);
    assert_eq!(result.subscription.status, SubscriptionStatus::Active);
    assert_eq!(result.message, "submitted");
    assert_eq!(qb.add_requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn correcting_wrong_offset_shifts_history_and_completes() {
    let wrong_feed = spawn_feed(vec![FeedItem {
        title: "Show Name S02E02 1080p WEB-DL",
        hash: HASH_OFFSET,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let fixed_feed = spawn_feed(vec![FeedItem {
        title: "Show Name S02E03 1080p WEB-DL",
        hash: HASH_E1_1080,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("offset-correct-history", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let wrong_site = add_site(&harness, "WrongOffsetSite", wrong_feed).await;
    let fixed_site = add_site(&harness, "FixedOffsetSite", fixed_feed).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let mut input = tv_subscription(admin.id, downloader_id, wrong_site);
    input.total_episodes = Some(2);
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");

    // 偏移一开始填错为 0：E02 被记成第 2 集。
    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(first.submitted, "{first:?}");
    assert_eq!(first.new_episodes, vec![2]);
    assert_eq!(first.subscription.downloaded_episodes, vec![2]);
    assert_eq!(first.subscription.status, SubscriptionStatus::Active);

    // 修正偏移为 -1，并把旧记录第 2 集按新偏移换算成第 1 集。
    let updated = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                episode_offset: Some(-1),
                downloaded_episodes: Some(vec![1]),
                site_ids: Some(vec![fixed_site]),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("offset correction");
    assert_eq!(updated.episode_offset, -1);
    assert_eq!(updated.downloaded_episodes, vec![1]);

    // E03 换算为第 2 集，补齐后正常完结。
    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("second check");
    assert!(second.submitted, "{second:?}");
    assert_eq!(second.new_episodes, vec![2]);
    assert_eq!(second.subscription.downloaded_episodes, vec![1, 2]);
    assert_eq!(second.subscription.status, SubscriptionStatus::Completed);
    assert!(second.completed, "{second:?}");
    assert_eq!(qb.add_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renumbering_second_half_keeps_first_half_history_and_completes() {
    let feed_addr = spawn_feed(vec![
        FeedItem {
            title: "Show Name S02E01 1080p WEB-DL",
            hash: HASH_E1_1080,
            seeders: 100,
            size: 2_000_000_000,
        },
        FeedItem {
            title: "Show Name S02E02 1080p WEB-DL",
            hash: HASH_E2_1080,
            seeders: 100,
            size: 2_000_000_000,
        },
    ])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("offset-renumber-history", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "RenumberSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.total_episodes = Some(4);
    input.downloaded_episodes = vec![1, 2];
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");

    // 后半季从 E01 重新编号：偏移 +2，前半季记录原样提交。
    let updated = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                episode_offset: Some(2),
                downloaded_episodes: Some(vec![1, 2]),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("offset renumber");
    assert_eq!(updated.episode_offset, 2);
    assert_eq!(updated.downloaded_episodes, vec![1, 2]);

    // E01 -> 3、E02 -> 4：后半季照常下载，最终正常完结。
    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(first.submitted, "{first:?}");
    assert_eq!(first.subscription.status, SubscriptionStatus::Active);
    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("second check");
    assert!(second.submitted, "{second:?}");
    assert_eq!(second.subscription.downloaded_episodes, vec![1, 2, 3, 4]);
    assert_eq!(second.subscription.status, SubscriptionStatus::Completed);
    assert!(second.completed, "{second:?}");
    assert_eq!(qb.add_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn episode_offset_shifts_submitted_and_downloaded_episodes() {
    struct Case {
        name: &'static str,
        title: &'static str,
        offset: i64,
        total_episodes: Option<i64>,
        downloaded: &'static [u32],
        submitted: bool,
        new_episodes: &'static [u32],
        stored_episodes: &'static [u32],
    }

    let cases = [
        Case {
            name: "negative offset maps S01E13 to episode 1",
            title: "Show Name S01E13 1080p WEB-DL",
            offset: -12,
            total_episodes: None,
            downloaded: &[],
            submitted: true,
            new_episodes: &[1],
            stored_episodes: &[1],
        },
        Case {
            name: "positive offset maps S01E13 to episode 14",
            title: "Show Name S01E13 1080p WEB-DL",
            offset: 1,
            total_episodes: None,
            downloaded: &[],
            submitted: true,
            new_episodes: &[14],
            stored_episodes: &[14],
        },
        Case {
            name: "offset below episode one is not submitted",
            title: "Show Name S01E13 1080p WEB-DL",
            offset: -13,
            total_episodes: None,
            downloaded: &[],
            submitted: false,
            new_episodes: &[],
            stored_episodes: &[],
        },
        Case {
            name: "already downloaded shifted episode is not submitted",
            title: "Show Name S01E13 1080p WEB-DL",
            offset: -12,
            total_episodes: None,
            downloaded: &[1],
            submitted: false,
            new_episodes: &[],
            stored_episodes: &[1],
        },
        Case {
            name: "multi-episode range shifts together",
            title: "Show Name S01E13-E14 1080p WEB-DL",
            offset: -12,
            total_episodes: None,
            downloaded: &[],
            submitted: true,
            new_episodes: &[1, 2],
            stored_episodes: &[1, 2],
        },
        Case {
            name: "shifted episode above total_episodes is not submitted",
            title: "Show Name S01E25 1080p WEB-DL",
            offset: -12,
            total_episodes: Some(12),
            downloaded: &[],
            submitted: false,
            new_episodes: &[],
            stored_episodes: &[],
        },
        Case {
            name: "range crossing total_episodes only records episodes within it",
            title: "Show Name S01E24-E25 1080p WEB-DL",
            offset: -12,
            total_episodes: Some(12),
            downloaded: &[],
            submitted: true,
            new_episodes: &[12],
            stored_episodes: &[12],
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let feed_addr = spawn_feed(vec![FeedItem {
            title: case.title,
            hash: HASH_OFFSET,
            seeders: 100,
            size: 2_000_000_000,
        }])
        .await;
        let (qb_addr, qb) = spawn_qb_mock().await;
        let harness =
            Harness::new(&format!("episode-offset-{index}"), ScraperConfig::default()).await;
        let admin = harness.admin().await;
        let site_id = add_site(&harness, "OffsetSite", feed_addr).await;
        let downloader_id = add_qb_downloader(&harness, qb_addr).await;
        let mut input = tv_subscription(admin.id, downloader_id, site_id);
        input.season = Some(1);
        input.total_episodes = case.total_episodes;
        input.episode_offset = case.offset;
        input.downloaded_episodes = case.downloaded.to_vec();
        let record = harness
            .subscription_service
            .create(&admin, input)
            .await
            .expect("subscription creates");
        let result = harness
            .subscription_service
            .check_subscription(&admin, record.id)
            .await
            .expect("subscription check");
        assert!(result.checked, "{}: {result:?}", case.name);
        assert_eq!(
            result.submitted, case.submitted,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.new_episodes, case.new_episodes,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.subscription.downloaded_episodes, case.stored_episodes,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            qb.add_requests(),
            usize::from(case.submitted),
            "{}: {result:?}",
            case.name
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offset_change_keeps_downloaded_episodes_and_submits_new_episode() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Show Name S01E01 1080p WEB-DL",
        hash: HASH_OFFSET,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("episode-offset-keeps-history", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "OffsetSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.season = Some(1);
    input.total_episodes = Some(24);
    input.downloaded_episodes = (1..=12).collect();
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");

    let updated = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                episode_offset: Some(12),
                downloaded_episodes: Some((1..=12).collect()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("offset update");
    assert_eq!(updated.episode_offset, 12);
    assert_eq!(
        updated.downloaded_episodes,
        (1..=12).collect::<Vec<u32>>(),
        "changing the offset must not shift recorded downloaded episodes"
    );

    let checked = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check after offset change");
    assert!(checked.checked, "{checked:?}");
    assert!(checked.submitted, "{checked:?}");
    assert_eq!(checked.new_episodes, vec![13], "{checked:?}");
    assert_eq!(
        checked.subscription.downloaded_episodes,
        (1..=13).collect::<Vec<u32>>()
    );
    assert_eq!(qb.add_requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offset_change_after_download_records_shifted_episode_without_second_torrent() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Show Name S01E13 1080p WEB-DL",
        hash: HASH_OFFSET,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("episode-offset-same-release", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "OffsetSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.season = Some(1);
    input.total_episodes = None;
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");

    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(first.submitted, "{first:?}");
    assert_eq!(first.new_episodes, vec![13]);
    assert_eq!(first.subscription.downloaded_episodes, vec![13]);
    assert_eq!(qb.add_requests(), 1);

    let updated = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                episode_offset: Some(-12),
                downloaded_episodes: Some(vec![13]),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("offset update");
    assert_eq!(updated.episode_offset, -12);
    assert_eq!(
        updated.downloaded_episodes,
        vec![13],
        "changing the offset must not shift recorded downloaded episodes"
    );

    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("second check");
    assert!(second.checked, "{second:?}");
    assert!(second.submitted, "{second:?}");
    assert_eq!(second.new_episodes, vec![1], "{second:?}");
    assert_eq!(
        second.subscription.downloaded_episodes,
        vec![1, 13],
        "{second:?}"
    );
    assert_eq!(
        qb.add_requests(),
        1,
        "same release must not be added twice to the downloader: {second:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn positive_offset_skips_library() {
    let feed_addr = spawn_feed(Vec::new()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let mut episodes = HashMap::new();
    episodes.insert(
        "series-offset".to_owned(),
        // 我们按原始集号入库：偏移 +2 时库里的 E03 是第 5 集，不能当成第 3 集。
        vec![emby_episode(2, 3)],
    );
    let (emby_addr, emby) = spawn_emby_mock_with_episodes(
        vec![json!({
            "Id": "series-offset",
            "Name": "Show Name",
            "Type": "Series",
            "ProductionYear": 2024,
            "ProviderIds": {"Tmdb": "999"}
        })],
        episodes,
    )
    .await;
    let harness = Harness::new("positive-offset-library", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: format!("http://{emby_addr}"),
            api_key: Some("emby-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("emby server creates");
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.episode_offset = 2;
    input.total_episodes = Some(5);
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked && !result.library_hit, "{result:?}");
    assert!(result.subscription.downloaded_episodes.is_empty());
    assert_eq!(emby.episode_requests.load(Ordering::SeqCst), 0);
    assert_eq!(qb.add_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn library_present_completes_subscription_without_downloading() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Library Movie 2020 1080p WEB-DL",
        hash: HASH_MOVIE,
        seeders: 50,
        size: 1_500_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let (emby_addr, emby) = spawn_emby_mock(vec![json!({
        "Id": "library-movie-123",
        "Name": "Library Movie",
        "Type": "Movie",
        "ProductionYear": 2020,
        "ProviderIds": {"Tmdb": "123"}
    })])
    .await;
    let harness = Harness::new("library", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: format!("http://{emby_addr}"),
            api_key: Some("emby-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("emby server creates");

    let record = harness
        .subscription_service
        .create(
            &admin,
            NewSubscription {
                user_id: admin.id,
                title: "Library Movie".to_owned(),
                media_type: MediaType::Movie,
                media_source: "tmdb".to_owned(),
                media_id: "123".to_owned(),
                year: Some(2020),
                season: None,
                episode_offset: 0,
                total_episodes: None,
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids: vec![site_id],
                downloader_id: Some(downloader_id),
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 300,
                next_check_at: None,
                priority_profile_id: None,
            },
        )
        .await
        .expect("movie subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked && result.library_hit, "{result:?}");
    assert!(!result.submitted);
    assert!(result.completed);
    assert_eq!(result.message, "library_present");
    assert_eq!(result.subscription.status, SubscriptionStatus::Completed);
    assert_eq!(
        qb.add_requests(),
        0,
        "library hit must not submit downloads"
    );
    assert!(emby.item_requests.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn movie_missing_from_library_stays_active() {
    let feed_addr = spawn_feed(Vec::new()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let (emby_addr, _emby) = spawn_emby_mock(vec![]).await;
    let harness = Harness::new("library-movie-missing", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: format!("http://{emby_addr}"),
            api_key: Some("emby-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("emby server creates");
    let record = harness
        .subscription_service
        .create(
            &admin,
            NewSubscription {
                user_id: admin.id,
                title: "Missing Movie".to_owned(),
                media_type: MediaType::Movie,
                media_source: "tmdb".to_owned(),
                media_id: "456".to_owned(),
                year: Some(2020),
                season: None,
                episode_offset: 0,
                total_episodes: None,
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids: vec![site_id],
                downloader_id: Some(downloader_id),
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 300,
                next_check_at: None,
                priority_profile_id: None,
            },
        )
        .await
        .expect("movie subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked, "{result:?}");
    assert!(!result.library_hit, "{result:?}");
    assert!(!result.submitted, "{result:?}");
    assert!(!result.completed, "{result:?}");
    assert_eq!(result.message, "no_candidates");
    assert_eq!(result.subscription.status, SubscriptionStatus::Active);
    assert_eq!(qb.add_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emby_tv_library_episodes_drive_completion_and_search() {
    struct Case {
        name: &'static str,
        library: Vec<Value>,
        total_episodes: Option<i64>,
        feed: &'static [u32],
        library_hit: bool,
        submitted: bool,
        new_episodes: &'static [u32],
        downloaded: &'static [u32],
        status: SubscriptionStatus,
    }
    let cases = [
        Case {
            name: "only season one in library still searches season two",
            library: vec![
                emby_episode(1, 1),
                emby_episode(1, 2),
                emby_episode(2, 20_000),
                emby_episode(2, 0),
            ],
            total_episodes: Some(2),
            feed: &[1, 2],
            library_hit: false,
            submitted: true,
            new_episodes: &[1],
            downloaded: &[1],
            status: SubscriptionStatus::Active,
        },
        Case {
            name: "partial season only fills missing episodes and stays active",
            library: vec![emby_episode(2, 1), emby_episode(2, 20_000)],
            total_episodes: Some(3),
            feed: &[1, 2],
            library_hit: false,
            submitted: true,
            new_episodes: &[2],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Active,
        },
        Case {
            name: "complete season completes from library",
            library: vec![emby_episode(2, 1), emby_episode(2, 2)],
            total_episodes: Some(2),
            feed: &[1, 2],
            library_hit: true,
            submitted: false,
            new_episodes: &[],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Completed,
        },
        Case {
            name: "library episodes do not complete when total_episodes is unknown",
            library: vec![emby_episode(2, 1), emby_episode(2, 2)],
            total_episodes: None,
            feed: &[1, 2],
            library_hit: false,
            submitted: false,
            new_episodes: &[],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Active,
        },
        Case {
            name: "virtual episodes do not count as present",
            library: vec![emby_episode(2, 1), emby_virtual_episode(2, 2)],
            total_episodes: Some(2),
            feed: &[1, 2],
            library_hit: false,
            submitted: true,
            new_episodes: &[2],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Completed,
        },
        Case {
            name: "IndexNumberEnd expands one file into both episodes",
            library: vec![emby_range_episode(2, 1, 2)],
            total_episodes: Some(2),
            feed: &[1, 2],
            library_hit: true,
            submitted: false,
            new_episodes: &[],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Completed,
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let feed_addr = spawn_feed(tv_feed(case.feed)).await;
        let (qb_addr, qb) = spawn_qb_mock().await;
        let mut episodes = HashMap::new();
        episodes.insert("series-1".to_owned(), case.library);
        let (emby_addr, _emby) = spawn_emby_mock_with_episodes(
            vec![json!({
                "Id": "series-1",
                "Name": "Show Name",
                "Type": "Series",
                "ProductionYear": 2024,
                "ProviderIds": {"Tmdb": "999"}
            })],
            episodes,
        )
        .await;
        let harness = Harness::new(
            &format!("emby-tv-library-{index}"),
            ScraperConfig::default(),
        )
        .await;
        let admin = harness.admin().await;
        let site_id = add_site(&harness, "LibSite", feed_addr).await;
        let downloader_id = add_qb_downloader(&harness, qb_addr).await;
        harness
            .servers
            .create(&NewMediaServer {
                name: "Mock Emby".to_owned(),
                kind: MediaServerKind::Emby,
                base_url: format!("http://{emby_addr}"),
                api_key: Some("emby-key".to_owned()),
                is_active: true,
                timeout_secs: 5,
            })
            .await
            .expect("emby server creates");
        let mut input = tv_subscription(admin.id, downloader_id, site_id);
        input.total_episodes = case.total_episodes;
        let record = harness
            .subscription_service
            .create(&admin, input)
            .await
            .expect("subscription creates");
        let result = harness
            .subscription_service
            .check_subscription(&admin, record.id)
            .await
            .expect("check");
        assert!(result.checked, "{}: {result:?}", case.name);
        assert_eq!(
            result.library_hit, case.library_hit,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.submitted, case.submitted,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.new_episodes, case.new_episodes,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.subscription.downloaded_episodes, case.downloaded,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.subscription.status, case.status,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            qb.add_requests(),
            usize::from(case.submitted),
            "{}: {result:?}",
            case.name
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn library_complete_stops_after_first_server_completes() {
    let feed_addr = spawn_feed(tv_feed(&[1, 2])).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let mut episodes = HashMap::new();
    episodes.insert(
        "series-1".to_owned(),
        vec![emby_episode(2, 1), emby_episode(2, 2)],
    );
    let series = vec![json!({
        "Id": "series-1",
        "Name": "Show Name",
        "Type": "Series",
        "ProductionYear": 2024,
        "ProviderIds": {"Tmdb": "999"}
    })];
    let (first_addr, first) = spawn_emby_mock_with_episodes(series.clone(), episodes).await;
    let (second_addr, second) = spawn_emby_mock_with_episodes(series, HashMap::new()).await;
    let harness = Harness::new("library-short-circuit", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    for (name, addr) in [("First Emby", first_addr), ("Second Emby", second_addr)] {
        harness
            .servers
            .create(&NewMediaServer {
                name: name.to_owned(),
                kind: MediaServerKind::Emby,
                base_url: format!("http://{addr}"),
                api_key: Some("emby-key".to_owned()),
                is_active: true,
                timeout_secs: 5,
            })
            .await
            .expect("emby server creates");
    }
    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked && result.library_hit, "{result:?}");
    assert!(!result.submitted, "{result:?}");
    assert!(result.completed, "{result:?}");
    assert_eq!(result.subscription.status, SubscriptionStatus::Completed);
    assert!(first.episode_requests.load(Ordering::SeqCst) > 0);
    assert_eq!(second.item_requests.load(Ordering::SeqCst), 0);
    assert_eq!(second.episode_requests.load(Ordering::SeqCst), 0);
    assert_eq!(qb.add_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tv_with_episode_offset_skips_library_and_uses_download_history() {
    fn episode_item(episode: u32) -> FeedItem {
        FeedItem {
            title: Box::leak(format!("Show Name S01E{episode:02} 1080p WEB-DL").into_boxed_str()),
            hash: Box::leak(format!("{episode:040x}").into_boxed_str()),
            seeders: 50,
            size: 2_000_000_000,
        }
    }
    let feed_before = spawn_feed((13..=24).map(episode_item).collect()).await;
    let feed_after = spawn_feed((13..=25).map(episode_item).collect()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let mut episodes = HashMap::new();
    episodes.insert(
        "series-1".to_owned(),
        (13..=24).map(|episode| emby_episode(1, episode)).collect(),
    );
    let (emby_addr, emby) = spawn_emby_mock_with_episodes(
        vec![json!({
            "Id": "series-1",
            "Name": "Show Name",
            "Type": "Series",
            "ProductionYear": 2024,
            "ProviderIds": {"Tmdb": "999"}
        })],
        episodes,
    )
    .await;
    let harness = Harness::new("tv-offset-library", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_before).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: format!("http://{emby_addr}"),
            api_key: Some("emby-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("emby server creates");
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.season = Some(1);
    input.episode_offset = -12;
    input.total_episodes = Some(24);
    input.downloaded_episodes = (1..=12).collect();
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");
    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(
        first.checked && !first.library_hit && !first.submitted,
        "{first:?}"
    );
    assert!(!first.message.starts_with("search_failed"), "{first:?}");
    assert_eq!(first.subscription.status, SubscriptionStatus::Active);
    assert_eq!(
        first.subscription.downloaded_episodes,
        (1..=12).collect::<Vec<_>>(),
        "{first:?}"
    );
    assert_eq!(qb.add_requests(), 0);
    assert_eq!(emby.item_requests.load(Ordering::SeqCst), 0);
    assert_eq!(emby.episode_requests.load(Ordering::SeqCst), 0);

    harness
        .sites
        .update(
            site_id,
            &SitePatch {
                url: Some(format!("http://{feed_after}")),
                rss: Some(Some(format!("http://{feed_after}/feed.xml"))),
                ..SitePatch::default()
            },
        )
        .await
        .expect("site updates");
    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("second check");
    assert!(second.checked && second.submitted, "{second:?}");
    assert_eq!(second.new_episodes, vec![13], "{second:?}");
    assert_eq!(
        second.subscription.downloaded_episodes,
        (1..=13).collect::<Vec<_>>(),
        "{second:?}"
    );
    assert_eq!(second.subscription.status, SubscriptionStatus::Active);
    assert_eq!(qb.add_requests(), 1);
    assert_eq!(emby.item_requests.load(Ordering::SeqCst), 0);
    assert_eq!(emby.episode_requests.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emby_tv_library_episodes_survive_offline_server() {
    let feed_addr = spawn_feed(tv_feed(&[1, 2, 3])).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let mut episodes = HashMap::new();
    episodes.insert("series-1".to_owned(), vec![emby_episode(2, 1)]);
    let (emby_addr, emby) = spawn_emby_mock_with_episodes(
        vec![json!({
            "Id": "series-1",
            "Name": "Show Name",
            "Type": "Series",
            "ProductionYear": 2024,
            "ProviderIds": {"Tmdb": "999"}
        })],
        episodes,
    )
    .await;
    let harness = Harness::new("emby-tv-offline", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: format!("http://{emby_addr}"),
            api_key: Some("emby-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("emby server creates");
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.total_episodes = Some(3);
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");
    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(first.checked && first.submitted, "{first:?}");
    assert_eq!(first.subscription.downloaded_episodes.len(), 2, "{first:?}");
    assert!(
        first.subscription.downloaded_episodes.contains(&1),
        "{first:?}"
    );
    assert_eq!(first.subscription.status, SubscriptionStatus::Active);

    emby.set_fail(true);
    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("offline check");
    assert!(second.checked && second.submitted, "{second:?}");
    assert_eq!(
        second.subscription.downloaded_episodes,
        vec![1, 2, 3],
        "offline search must keep previously merged library episodes: {second:?}"
    );
    assert_eq!(second.subscription.status, SubscriptionStatus::Completed);
    assert_eq!(qb.add_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plex_tv_library_episodes_filter_season_and_movies_stay_boolean() {
    struct Case {
        name: &'static str,
        leaves: Vec<Value>,
        feed: &'static [u32],
        library_hit: bool,
        submitted: bool,
        new_episodes: &'static [u32],
        downloaded: &'static [u32],
        status: SubscriptionStatus,
    }
    let cases = [
        Case {
            name: "only season one in Plex still searches season two",
            leaves: vec![
                json!({"type": "episode", "parentIndex": 1, "index": 1, "Media": [{"id": 1}]}),
                json!({"type": "episode", "parentIndex": 1, "index": 2, "Media": [{"id": 2}]}),
            ],
            feed: &[1, 2],
            library_hit: false,
            submitted: true,
            new_episodes: &[1],
            downloaded: &[1],
            status: SubscriptionStatus::Active,
        },
        Case {
            name: "partial Plex season only fills missing episodes",
            leaves: vec![
                json!({"type": "episode", "parentIndex": 2, "index": 1, "Media": [{"id": 1}]}),
            ],
            feed: &[1, 2],
            library_hit: false,
            submitted: true,
            new_episodes: &[2],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Completed,
        },
        Case {
            name: "complete Plex season completes from library",
            leaves: vec![
                json!({"type": "episode", "parentIndex": 2, "index": 1, "Media": [{"id": 1}]}),
                json!({"type": "episode", "parentIndex": 2, "index": 2, "Media": [{"id": 2}]}),
            ],
            feed: &[1, 2],
            library_hit: true,
            submitted: false,
            new_episodes: &[],
            downloaded: &[1, 2],
            status: SubscriptionStatus::Completed,
        },
    ];

    for (index, case) in cases.into_iter().enumerate() {
        let feed_addr = spawn_feed(tv_feed(case.feed)).await;
        let (qb_addr, qb) = spawn_qb_mock().await;
        let mut leaves = HashMap::new();
        leaves.insert("42".to_owned(), case.leaves);
        let (plex_addr, _plex) = spawn_plex_mock(
            vec![json!({
                "type": "show",
                "title": "Show Name",
                "year": 2024,
                "ratingKey": "42",
                "guid": "plex://show/abc"
            })],
            leaves,
        )
        .await;
        let harness = Harness::new(
            &format!("plex-tv-library-{index}"),
            ScraperConfig::default(),
        )
        .await;
        let admin = harness.admin().await;
        let site_id = add_site(&harness, "LibSite", feed_addr).await;
        let downloader_id = add_qb_downloader(&harness, qb_addr).await;
        harness
            .servers
            .create(&NewMediaServer {
                name: "Mock Plex".to_owned(),
                kind: MediaServerKind::Plex,
                base_url: format!("http://{plex_addr}"),
                api_key: Some("plex-key".to_owned()),
                is_active: true,
                timeout_secs: 5,
            })
            .await
            .expect("plex server creates");
        let record = harness
            .subscription_service
            .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
            .await
            .expect("subscription creates");
        let result = harness
            .subscription_service
            .check_subscription(&admin, record.id)
            .await
            .expect("check");
        assert!(result.checked, "{}: {result:?}", case.name);
        assert_eq!(
            result.library_hit, case.library_hit,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.submitted, case.submitted,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.new_episodes, case.new_episodes,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.subscription.downloaded_episodes, case.downloaded,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            result.subscription.status, case.status,
            "{}: {result:?}",
            case.name
        );
        assert_eq!(
            qb.add_requests(),
            usize::from(case.submitted),
            "{}: {result:?}",
            case.name
        );
    }

    // 电影仍只问“库里有没有”。
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Library Movie 2020 1080p WEB-DL",
        hash: HASH_MOVIE,
        seeders: 50,
        size: 1_500_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let (plex_addr, _plex) = spawn_plex_mock(
        vec![json!({
            "type": "movie",
            "title": "Library Movie",
            "year": 2020,
            "ratingKey": "7",
            "guid": "plex://movie/abc"
        })],
        HashMap::new(),
    )
    .await;
    let harness = Harness::new("plex-movie-library", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LibSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    harness
        .servers
        .create(&NewMediaServer {
            name: "Mock Plex".to_owned(),
            kind: MediaServerKind::Plex,
            base_url: format!("http://{plex_addr}"),
            api_key: Some("plex-key".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("plex server creates");
    let record = harness
        .subscription_service
        .create(
            &admin,
            NewSubscription {
                user_id: admin.id,
                title: "Library Movie".to_owned(),
                media_type: MediaType::Movie,
                media_source: "tmdb".to_owned(),
                media_id: "123".to_owned(),
                year: Some(2020),
                season: None,
                episode_offset: 0,
                total_episodes: None,
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids: vec![site_id],
                downloader_id: Some(downloader_id),
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 300,
                next_check_at: None,
                priority_profile_id: None,
            },
        )
        .await
        .expect("movie subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("movie check");
    assert!(result.checked && result.library_hit, "{result:?}");
    assert!(!result.submitted, "{result:?}");
    assert!(result.completed, "{result:?}");
    assert_eq!(result.message, "library_present");
    assert_eq!(qb.add_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_permissions_isolate_owners_and_pause_resume() {
    let harness = Harness::new("isolation", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let alice = harness.user("alice").await;
    let bob = harness.user("bob").await;

    // 直接落库为 alice 创建订阅（服务 create 永远以 actor 为所有者）。
    let record = harness
        .subscriptions
        .create(&NewSubscription {
            site_ids: Vec::new(),
            downloader_id: None,
            priority_profile_id: None,
            ..tv_subscription(alice.id, 0, 0)
        })
        .await
        .expect("alice subscription");
    // 0 号下载器不存在，创建时被服务校验拒绝。
    let invalid = harness
        .subscription_service
        .create(&alice, tv_subscription(alice.id, 0, 0))
        .await
        .expect_err("missing downloader must be rejected");
    assert!(
        matches!(
            invalid,
            SubscribeError::InvalidInput {
                field: "downloader_id",
                ..
            }
        ),
        "{invalid:?}"
    );

    // bob 看不到 alice 的订阅，任何写操作都返回 NotFound。
    assert!(matches!(
        harness.subscription_service.get(&bob, record.id).await,
        Err(SubscribeError::NotFound(_))
    ));
    assert!(matches!(
        harness
            .subscription_service
            .update(
                &bob,
                record.id,
                &SubscriptionPatch {
                    title: Some("Hijacked".to_owned()),
                    ..SubscriptionPatch::default()
                }
            )
            .await,
        Err(SubscribeError::NotFound(_))
    ));
    assert!(matches!(
        harness.subscription_service.delete(&bob, record.id).await,
        Err(SubscribeError::NotFound(_))
    ));
    assert!(matches!(
        harness
            .subscription_service
            .check_subscription(&bob, record.id)
            .await,
        Err(SubscribeError::NotFound(_))
    ));
    assert!(matches!(
        harness.subscription_service.pause(&bob, record.id).await,
        Err(SubscribeError::NotFound(_))
    ));
    let stored = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(stored.title, "Show Name");

    // 列表可见性：普通用户仅自己，超管全量。
    let (alice_items, alice_total) = harness
        .subscription_service
        .list(&alice, None, None, 1, 20)
        .await
        .expect("alice list");
    assert_eq!(alice_total, 1);
    assert!(alice_items.iter().all(|item| item.user_id == alice.id));
    let (bob_items, bob_total) = harness
        .subscription_service
        .list(&bob, None, None, 1, 20)
        .await
        .expect("bob list");
    assert_eq!(bob_total, 0);
    assert!(bob_items.is_empty());
    let (admin_items, admin_total) = harness
        .subscription_service
        .list(&admin, None, None, 1, 20)
        .await
        .expect("admin list");
    assert_eq!(admin_total, 1);
    assert_eq!(admin_items[0].id, record.id);

    // alice 可更新、暂停、恢复；暂停后检查冲突；恢复后重新 active。
    let updated = harness
        .subscription_service
        .update(
            &alice,
            record.id,
            &SubscriptionPatch {
                title: Some("Show Name Renamed".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("owner update");
    assert_eq!(updated.title, "Show Name Renamed");
    harness
        .subscription_service
        .pause(&alice, record.id)
        .await
        .expect("pause");
    let paused = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(paused.status, SubscriptionStatus::Paused);
    let conflict = harness
        .subscription_service
        .check_subscription(&alice, record.id)
        .await
        .expect_err("paused check must conflict");
    assert!(
        matches!(conflict, SubscribeError::Conflict(_)),
        "{conflict:?}"
    );
    harness
        .subscription_service
        .resume(&alice, record.id)
        .await
        .expect("resume");
    let resumed = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(resumed.status, SubscriptionStatus::Active);
    assert!(resumed.next_check_at > 0);
    // 超管可删除任意订阅。
    harness
        .subscription_service
        .delete(&admin, record.id)
        .await
        .expect("admin delete");
    assert!(
        harness
            .subscriptions
            .get_by_id(record.id)
            .await
            .expect("read")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduler_checks_due_subscriptions_and_stops_after_shutdown() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Show Name S02E01 1080p WEB-DL",
        hash: HASH_E1_1080,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("scheduler", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "SchedSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let record = harness
        .subscription_service
        .create(
            &admin,
            NewSubscription {
                total_episodes: Some(3),
                priority_profile_id: None,
                ..tv_subscription(admin.id, downloader_id, site_id)
            },
        )
        .await
        .expect("subscription creates");
    // 下一次检查时间提前到过去，确保 tick 立即命中。
    harness
        .subscriptions
        .update(
            record.id,
            None,
            &SubscriptionPatch {
                next_check_at: Some(omni_storage::unix_now() - 10),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("due update");

    let scheduler = SubscriptionScheduler::new(
        harness.subscription_service.clone(),
        Duration::from_millis(50),
        16,
        2,
    );
    let cloned = scheduler.clone();
    drop(cloned);
    assert!(!scheduler.is_shutdown(), "dropping a clone must not cancel");
    scheduler.start();
    let cloned = scheduler.clone();
    drop(cloned);
    assert!(!scheduler.is_shutdown(), "dropping a clone must not cancel");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut checked = false;
    while Instant::now() < deadline {
        let current = harness
            .subscriptions
            .get_by_id(record.id)
            .await
            .expect("read")
            .expect("exists");
        if !current.downloaded_episodes.is_empty() {
            checked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(checked, "scheduler did not check due subscription");
    let after = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(after.downloaded_episodes, vec![1]);
    assert_eq!(after.status, SubscriptionStatus::Active);
    assert!(after.last_checked_at.is_some());
    assert_eq!(qb.add_requests(), 1);

    scheduler.shutdown().await;
    assert!(scheduler.is_shutdown());
    // 停机后即使把 next_check_at 改回过去，也不会再被调度。
    let last_checked = after.last_checked_at;
    harness
        .subscriptions
        .update_check_state(
            record.id,
            admin.id,
            after.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &after.downloaded_episodes,
                status: after.status,
                last_checked_at: last_checked.unwrap_or_default(),
                next_check_at: omni_storage::unix_now() - 10,
                last_error: None,
            },
        )
        .await
        .expect("reset due");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let final_state = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(final_state.last_checked_at, last_checked);
    assert_eq!(final_state.downloaded_episodes, vec![1]);
    assert_eq!(qb.add_requests(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_during_search_prevents_submission() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let feed_addr = spawn_feed_gated(feed_items(), Arc::clone(&hits), Arc::clone(&gate)).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("pause-search", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "PauseSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let service = harness.subscription_service.clone();
    let actor = admin.clone();
    let id = record.id;
    let task = tokio::spawn(async move { service.check_subscription(&actor, id).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(hits.load(Ordering::SeqCst) >= 1, "search did not start");
    harness
        .subscription_service
        .pause(&admin, record.id)
        .await
        .expect("pause during search");
    gate.notify_waiters();
    let result = task.await.expect("check task joins");
    assert!(
        matches!(result, Err(SubscribeError::Conflict(_))),
        "expected conflict, got {result:?}"
    );
    assert_eq!(
        qb.add_requests(),
        0,
        "must not submit after concurrent pause"
    );
    let final_record = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(final_record.status, SubscriptionStatus::Paused);
    assert!(final_record.downloaded_episodes.is_empty());
    assert!(final_record.last_checked_at.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_during_submit_is_not_overwritten_by_cas_writeback() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock_with_gate(Arc::clone(&gate)).await;
    let harness = Harness::new("pause-submit", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "SubmitSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let service = harness.subscription_service.clone();
    let actor = admin.clone();
    let id = record.id;
    let task = tokio::spawn(async move { service.check_subscription(&actor, id).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    while qb.add_started() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(qb.add_started() >= 1, "submit did not start");
    harness
        .subscription_service
        .pause(&admin, record.id)
        .await
        .expect("pause during submit");
    gate.notify_one();
    let result = task.await.expect("check task joins");
    assert!(
        matches!(result, Err(SubscribeError::Conflict(_))),
        "expected conflict, got {result:?}"
    );
    assert_eq!(qb.add_requests(), 1, "submit had already started");
    let final_record = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(final_record.status, SubscriptionStatus::Paused);
    assert!(
        final_record.downloaded_episodes.is_empty(),
        "CAS failure must not write downloaded episodes"
    );
    assert!(final_record.last_checked_at.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_history_keeps_downloading_after_one_thousand() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Show Name S02E1001 1080p WEB-DL",
        hash: HASH_E1_1080,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("episode-long", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "LongSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.total_episodes = Some(1_001);
    input.downloaded_episodes = (1..=1_000).collect();
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked, "{result:?}");
    assert!(result.submitted, "episode 1001 must still be downloadable");
    assert_eq!(result.new_episodes, vec![1_001]);
    assert!(result.completed);
    assert_eq!(qb.add_requests(), 1);
    let stored = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read")
        .expect("exists");
    assert_eq!(stored.status, SubscriptionStatus::Completed);
    assert_eq!(stored.downloaded_episodes.len(), 1_001);
    assert!(stored.downloaded_episodes.contains(&1_001));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tv_season_pack_without_total_cases() {
    // （用例、库里的集、已有集、已有任务的（归属, 季号）、是否提交整季包）
    type Case = (
        &'static str,
        &'static [u32],
        &'static [u32],
        Option<(&'static str, i64)>,
        bool,
    );
    let cases: [Case; 8] = [
        ("no history and no task", &[], &[], None, true),
        ("empty list with task", &[], &[], Some(("admin", 2)), true),
        ("history without task", &[], &[1], None, true),
        ("history with task", &[], &[1], Some(("admin", 2)), false),
        ("partial library without task", &[1], &[], None, true),
        (
            "partial library with task",
            &[1],
            &[],
            Some(("admin", 2)),
            false,
        ),
        ("other season task", &[1], &[], Some(("admin", 1)), true),
        ("other user task", &[1], &[], Some(("alice", 2)), true),
    ];

    for (name, library, downloaded, task, submitted) in cases {
        let feed_addr = spawn_feed(vec![FeedItem {
            title: "Show Name S02 Complete 1080p WEB-DL",
            hash: HASH_E1_1080,
            seeders: 50,
            size: 8_000_000_000,
        }])
        .await;
        let (qb_addr, qb) = spawn_qb_mock().await;
        let mut episodes = HashMap::new();
        if !library.is_empty() {
            episodes.insert(
                "series-1".to_owned(),
                library
                    .iter()
                    .map(|episode| emby_episode(2, i64::from(*episode)))
                    .collect(),
            );
        }
        let (emby_addr, _emby) = spawn_emby_mock_with_episodes(
            vec![json!({
                "Id": "series-1",
                "Name": "Show Name",
                "Type": "Series",
                "ProductionYear": 2024,
                "ProviderIds": {"Tmdb": "999"}
            })],
            episodes,
        )
        .await;
        let harness = Harness::new(name, ScraperConfig::default()).await;
        let admin = harness.admin().await;
        let site_id = add_site(&harness, "PackSite", feed_addr).await;
        let downloader_id = add_qb_downloader(&harness, qb_addr).await;
        harness
            .servers
            .create(&NewMediaServer {
                name: "Mock Emby".to_owned(),
                kind: MediaServerKind::Emby,
                base_url: format!("http://{emby_addr}"),
                api_key: Some("emby-key".to_owned()),
                is_active: true,
                timeout_secs: 5,
            })
            .await
            .expect("emby server creates");
        if let Some((owner, season)) = task {
            let owner_id = if owner == "admin" {
                admin.id
            } else {
                harness.user(owner).await.id
            };
            harness
                .tasks
                .upsert(&NewDownloadTask {
                    downloader_id,
                    user_id: owner_id,
                    info_hash: HASH_OFFSET.to_owned(),
                    alternate_hash: None,
                    title: "Existing submission".to_owned(),
                    site_id: Some(site_id),
                    site_name: Some("PackSite".to_owned()),
                    media_type: MediaType::Tv,
                    media_source: Some("tmdb".to_owned()),
                    media_id: Some("999".to_owned()),
                    season: Some(season),
                    episodes: Some("1".to_owned()),
                    save_path: None,
                    category: None,
                    tags: Vec::new(),
                    size_bytes: 0,
                    status: DownloadStatus::Queued,
                })
                .await
                .expect("task creates");
        }
        let mut input = tv_subscription(admin.id, downloader_id, site_id);
        input.total_episodes = None;
        input.downloaded_episodes = downloaded.to_vec();
        let record = harness
            .subscription_service
            .create(&admin, input)
            .await
            .expect("subscription creates");
        let result = harness
            .subscription_service
            .check_subscription(&admin, record.id)
            .await
            .expect("check");
        assert_eq!(result.submitted, submitted, "{name}: {result:?}");
        assert_eq!(result.completed, submitted, "{name}: {result:?}");
        assert_eq!(qb.add_requests(), usize::from(submitted), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduler_skips_inactive_owner_subscriptions() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Show Name S02E01 1080p WEB-DL",
        hash: HASH_E1_1080,
        seeders: 100,
        size: 2_000_000_000,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("inactive-owner", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "OwnerSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    for index in 0..16 {
        let inactive = harness.inactive_user(&format!("inactive-{index}")).await;
        harness
            .subscriptions
            .create(&NewSubscription {
                user_id: inactive.id,
                title: "Inactive Show".to_owned(),
                media_type: MediaType::Tv,
                media_source: "tmdb".to_owned(),
                media_id: format!("inactive-{index}"),
                year: Some(2024),
                season: Some(2),
                episode_offset: 0,
                total_episodes: Some(1),
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids: vec![site_id],
                downloader_id: Some(downloader_id),
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 300,
                next_check_at: Some(omni_storage::unix_now() - 100),
                priority_profile_id: None,
            })
            .await
            .expect("inactive subscription creates");
    }
    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("active subscription creates");
    let scheduler = SubscriptionScheduler::new(
        harness.subscription_service.clone(),
        Duration::from_millis(50),
        16,
        2,
    );
    scheduler.start();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut checked = false;
    while Instant::now() < deadline {
        let current = harness
            .subscriptions
            .get_by_id(record.id)
            .await
            .expect("read")
            .expect("exists");
        if !current.downloaded_episodes.is_empty() {
            checked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(checked, "active owner starved by inactive owners");
    assert_eq!(qb.add_requests(), 1);
    scheduler.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduler_shutdown_is_bounded_during_slow_check() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let feed_addr = spawn_feed_gated(feed_items(), Arc::clone(&hits), Arc::clone(&gate)).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("slow-scheduler", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "SlowSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let _record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let scheduler = SubscriptionScheduler::with_shutdown_timeout(
        harness.subscription_service.clone(),
        Duration::from_millis(50),
        16,
        2,
        Duration::from_millis(200),
    );
    scheduler.start();
    let deadline = Instant::now() + Duration::from_secs(5);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "scheduled check did not start"
    );
    let started = Instant::now();
    scheduler.shutdown().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "scheduler shutdown hung for {elapsed:?}"
    );
    assert!(scheduler.is_shutdown());
    assert_eq!(qb.add_requests(), 0);
    gate.notify_waiters();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduler_shutdown_gracefully_finishes_inflight_submission_writeback() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock_with_gate(Arc::clone(&gate)).await;
    let harness = Harness::new("scheduler-graceful-submit", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "GracefulSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let record = harness
        .subscription_service
        .create(&admin, tv_subscription(admin.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let scheduler = SubscriptionScheduler::with_shutdown_timeout(
        harness.subscription_service.clone(),
        Duration::from_millis(50),
        16,
        2,
        Duration::from_secs(2),
    );
    scheduler.start();
    let deadline = Instant::now() + Duration::from_secs(5);
    while qb.add_started() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        qb.add_started() >= 1,
        "scheduled submission did not reach qBittorrent add"
    );
    let scheduler_for_shutdown = scheduler.clone();
    let shutdown = tokio::spawn(async move {
        scheduler_for_shutdown.shutdown().await;
    });
    // 让 shutdown 进入等待宽限期后再放行 qB add。
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(3), shutdown)
        .await
        .expect("scheduler shutdown completes within grace")
        .expect("shutdown task joins");
    assert!(scheduler.is_shutdown());
    let (tasks, total) = harness
        .tasks
        .list_page(Some(admin.id), 1, 10)
        .await
        .expect("download tasks list");
    assert_eq!(
        total, 1,
        "in-flight submission must upsert download_tasks before shutdown returns: {tasks:?}"
    );
    let stored = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("read subscription")
        .expect("exists");
    assert_eq!(stored.downloaded_episodes, vec![1]);
    assert_eq!(stored.status, SubscriptionStatus::Active);
    assert!(
        stored.last_checked_at.is_some(),
        "CAS writeback must complete before graceful shutdown returns"
    );
    // 二次手动检查应选择 E02 并成功，而不是重推 E01 报永久 torrent_already_exists。
    gate.notify_one();
    let second = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("second check after graceful shutdown");
    assert!(second.checked && second.submitted, "{second:?}");
    assert_eq!(second.new_episodes, vec![2]);
    let title = second.torrent_title.clone().unwrap_or_default();
    assert!(title.contains("S02E02"), "second title: {title}");
    assert_eq!(qb.add_requests(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_owner_check_advances_next_check_without_submitting() {
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("inactive-owner-check", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let owner = harness.user("owner").await;
    let site_id = add_site(&harness, "OwnerCheckSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;
    let record = harness
        .subscriptions
        .create(&tv_subscription(owner.id, downloader_id, site_id))
        .await
        .expect("subscription creates");
    let before = record.next_check_at;
    harness
        .users
        .update(
            owner.id,
            &UserPatch {
                is_active: Some(false),
                ..UserPatch::default()
            },
        )
        .await
        .expect("owner deactivates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check");
    assert!(result.checked, "{result:?}");
    assert!(!result.submitted);
    assert_eq!(result.message, "owner_inactive");
    assert_eq!(result.subscription.status, SubscriptionStatus::Active);
    assert!(
        result.subscription.next_check_at > before,
        "inactive owner must advance next_check_at"
    );
    assert_eq!(qb.add_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inactive_downloader_is_rejected_on_create_and_update() {
    let harness = Harness::new("inactive-downloader", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let inactive_id = harness
        .downloaders
        .create(&NewDownloader {
            name: "inactive-qb".to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: "http://127.0.0.1:1".to_owned(),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: Some("/downloads".to_owned()),
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: false,
            timeout_secs: 5,
        })
        .await
        .expect("inactive downloader creates")
        .id;
    let mut input = tv_subscription(admin.id, inactive_id, 0);
    input.site_ids = Vec::new();
    let error = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect_err("inactive downloader must be rejected");
    assert!(
        matches!(
            error,
            SubscribeError::InvalidInput {
                field: "downloader_id",
                ..
            }
        ),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn subscription_uses_bound_priority_profile_and_default_fallback() {
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, _qb) = spawn_qb_mock().await;
    let harness = Harness::new("profile-sub", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "TvSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;

    // 仅允许 720p 的方案。
    let profile = harness
        .priority_profiles
        .create(&NewPriorityProfile {
            name: "720 Only".to_owned(),
            description: "only 720p".to_owned(),
            is_default: false,
            rules_json: r#"{"filter":{"resolutions":["720p"]},"weights":{},"custom_rules":[]}"#
                .to_owned(),
        })
        .await
        .expect("profile creates");

    // 订阅绑定方案：巡检按方案硬过滤 + 评分选优，选中 720p 而不是默认评分更高的 1080p。
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.priority_profile_id = Some(profile.id);
    input.total_episodes = Some(1);
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");
    assert_eq!(record.priority_profile_id, Some(profile.id));
    let first = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("first check");
    assert!(first.submitted, "{first:?}");
    let title = first.torrent_title.clone().unwrap_or_default();
    assert!(title.contains("720p"), "expected 720p, got {title}");
    assert_eq!(first.info_hash.as_deref(), Some(HASH_E1_720));

    // 未绑定订阅回退全局默认方案（设为 720 Only）→ 同样选中 720p。
    harness
        .priority_profiles
        .update(
            profile.id,
            &PriorityProfilePatch {
                is_default: Some(true),
                ..PriorityProfilePatch::default()
            },
        )
        .await
        .expect("set default");
    let mut input_default = tv_subscription(admin.id, downloader_id, site_id);
    input_default.media_id = "998".to_owned();
    input_default.total_episodes = Some(1);
    let record_default = harness
        .subscription_service
        .create(&admin, input_default)
        .await
        .expect("default subscription creates");
    assert_eq!(record_default.priority_profile_id, None);
    let second = harness
        .subscription_service
        .check_subscription(&admin, record_default.id)
        .await
        .expect("default check");
    assert!(second.submitted, "{second:?}");
    assert!(
        second
            .torrent_title
            .as_deref()
            .unwrap_or_default()
            .contains("720p")
    );

    // 取消默认方案 → 回退内置默认权重，未绑定订阅选中 1080p。
    harness
        .priority_profiles
        .update(
            profile.id,
            &PriorityProfilePatch {
                is_default: Some(false),
                ..PriorityProfilePatch::default()
            },
        )
        .await
        .expect("unset default");
    let mut input_fallback = tv_subscription(admin.id, downloader_id, site_id);
    input_fallback.media_id = "997".to_owned();
    input_fallback.total_episodes = Some(1);
    let record_fallback = harness
        .subscription_service
        .create(&admin, input_fallback)
        .await
        .expect("fallback subscription creates");
    let third = harness
        .subscription_service
        .check_subscription(&admin, record_fallback.id)
        .await
        .expect("fallback check");
    assert!(third.submitted, "{third:?}");
    let title = third.torrent_title.clone().unwrap_or_default();
    assert!(title.contains("1080p"), "expected 1080p, got {title}");
    assert_eq!(third.info_hash.as_deref(), Some(HASH_E1_1080));

    // PATCH 双 Option 语义：Some(None) 解绑；省略保留绑定。
    let cleared = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                priority_profile_id: Some(None),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("clear binding");
    assert_eq!(cleared.priority_profile_id, None);
    let rebound = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                priority_profile_id: Some(Some(profile.id)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("bind");
    assert_eq!(rebound.priority_profile_id, Some(profile.id));
    let kept = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                title: Some("Show Name Renamed".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("keep binding");
    assert_eq!(kept.priority_profile_id, Some(profile.id));

    // 绑定不存在方案返回 InvalidData（而非 FK 错误）。
    let error = harness
        .subscription_service
        .update(
            &admin,
            record.id,
            &SubscriptionPatch {
                priority_profile_id: Some(Some(999_999)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("missing profile must be rejected");
    assert!(
        matches!(
            error,
            SubscribeError::Storage(omni_storage::StorageError::InvalidData(_))
        ),
        "unexpected error: {error:?}"
    );

    // 删除方案后既有订阅绑定自动置 NULL。
    assert!(
        harness
            .priority_profiles
            .delete(profile.id)
            .await
            .expect("delete")
    );
    let reloaded = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(reloaded.priority_profile_id, None);
}

#[tokio::test]
async fn subscription_corrupt_priority_profile_fails_closed() {
    let feed_addr = spawn_feed(feed_items()).await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("profile-corrupt", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "TvSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;

    let profile = harness
        .priority_profiles
        .create(&NewPriorityProfile {
            name: "Corrupted".to_owned(),
            description: String::new(),
            is_default: false,
            rules_json: r#"{"filter":{"resolutions":["720p"]},"weights":{},"custom_rules":[]}"#
                .to_owned(),
        })
        .await
        .expect("profile creates");
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.priority_profile_id = Some(profile.id);
    input.total_episodes = Some(1);
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");

    // 直接破坏落库规则 JSON（绕过 API 校验），模拟数据损坏。
    sqlx::query("UPDATE priority_profiles SET rules_json = ? WHERE id = ?")
        .bind("not valid json")
        .bind(profile.id)
        .execute(harness.db.pool())
        .await
        .expect("corrupt rules");

    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check completes without submitting");
    assert!(result.checked, "{result:?}");
    assert!(!result.submitted, "{result:?}");
    assert!(result.torrent_title.is_none(), "{result:?}");
    assert_eq!(result.message, "priority_profile_unavailable");
    assert_eq!(
        result.subscription.last_error.as_deref(),
        Some("priority_profile_unavailable")
    );
    assert!(result.subscription.downloaded_episodes.is_empty());
    assert_eq!(
        qb.add_requests(),
        0,
        "fail-closed must not submit downloads"
    );
}

#[tokio::test]
async fn subscription_size_zero_is_rejected_by_size_filter() {
    let feed_addr = spawn_feed(vec![FeedItem {
        title: "Show Name S02E01 720p WEB-DL",
        hash: HASH_E1_720,
        seeders: 100,
        size: 0,
    }])
    .await;
    let (qb_addr, qb) = spawn_qb_mock().await;
    let harness = Harness::new("profile-size-zero", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let site_id = add_site(&harness, "TvSite", feed_addr).await;
    let downloader_id = add_qb_downloader(&harness, qb_addr).await;

    let profile = harness
        .priority_profiles
        .create(&NewPriorityProfile {
            name: "Max 20GB".to_owned(),
            description: String::new(),
            is_default: false,
            rules_json: r#"{"filter":{"max_size_gb":20.0},"weights":{},"custom_rules":[]}"#
                .to_owned(),
        })
        .await
        .expect("profile creates");
    let mut input = tv_subscription(admin.id, downloader_id, site_id);
    input.priority_profile_id = Some(profile.id);
    input.total_episodes = Some(1);
    let record = harness
        .subscription_service
        .create(&admin, input)
        .await
        .expect("subscription creates");
    let result = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("check completes");
    assert!(result.checked, "{result:?}");
    assert!(!result.submitted, "size=0 must be rejected by max_size_gb");
    assert_eq!(result.message, "no_candidates");
    assert_eq!(qb.add_requests(), 0);
}
