//! Phase 5 订阅服务集成测试：RSS 站点 + qBittorrent + Emby mock 全链路。

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use common::{Harness, magnet, spawn_router};
use omni_clients::ScraperConfig;
use omni_core::{Event, MediaType};
use omni_engine::{SubscribeError, SubscriptionScheduler};
use omni_storage::{
    DownloaderKind, MediaServerKind, NewDownloader, NewMediaServer, NewSite, NewSubscription,
    SubscriptionPatch, SubscriptionStatus,
};
use serde_json::{Value, json};

const HASH_E1_1080: &str = "1111111111111111111111111111111111111111";
const HASH_E1_720: &str = "2222222222222222222222222222222222222222";
const HASH_E2_1080: &str = "3333333333333333333333333333333333333333";
const HASH_MOVIE: &str = "4444444444444444444444444444444444444444";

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
        }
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
    let mock = QbMock::new();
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
    item_requests: Arc<AtomicUsize>,
}

async fn spawn_emby_mock(items: Vec<Value>) -> (SocketAddr, EmbyMock) {
    let mock = EmbyMock {
        items: Arc::new(Mutex::new(items)),
        item_requests: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .route("/Items", get(emby_items))
        .route(
            "/System/Info",
            get(|| async { Json(json!({"ServerName":"Mock Emby","Version":"4.8.0"})) }),
        )
        .with_state(mock.clone());
    let addr = spawn_router(router).await;
    (addr, mock)
}

async fn emby_items(State(mock): State<EmbyMock>) -> Json<Value> {
    mock.item_requests.fetch_add(1, Ordering::SeqCst);
    let items = mock.items.lock().expect("emby lock").clone();
    Json(json!({ "Items": items }))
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
    assert!(!scheduler.is_shutdown());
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
            &after.downloaded_episodes,
            after.status,
            last_checked.unwrap_or_default(),
            omni_storage::unix_now() - 10,
            None,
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
