//! omni-engine 搜索子系统集成测试：本地 axum/RSS mock 站点 + 临时 SQLite。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::Response;
use omni_clients::{HttpClient, MediaScraper, ScraperConfig, TmdbConfig};
use omni_core::MediaType;
use omni_engine::{MediaSearchQuery, SearchEngine, SearchError, SearchQuery, SearchStreamEvent};
use omni_storage::{
    CredentialVault, Database, MetadataCacheRepo, NewSite, SitePatch, SiteRecord, SiteRepo,
    SiteStatisticRepo,
};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// 测试环境
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct TestEnv {
    _dir: TempDir,
    _db: Database,
    engine: SearchEngine,
    scraper: MediaScraper,
    sites: SiteRepo,
    stats: SiteStatisticRepo,
}

async fn test_env_with(config: ScraperConfig) -> TestEnv {
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("omnipilot-engine-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path).expect("temp dir is created");
    let dir = TempDir { path };
    let db_path = dir.path.join("test.db");
    let db = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("test database initializes");
    let pool = db.pool().clone();
    let vault = CredentialVault::from_master_key(&[0x5A; 32]).expect("test vault builds");
    let sites = SiteRepo::new(pool.clone(), vault);
    let stats = SiteStatisticRepo::new(pool.clone());
    let scraper = MediaScraper::new(config, MetadataCacheRepo::new(pool)).expect("scraper builds");
    let http = HttpClient::new(8, 4).expect("http client builds");
    let engine = SearchEngine::new(http, sites.clone(), stats.clone(), scraper.clone());
    TestEnv {
        _dir: dir,
        _db: db,
        engine,
        scraper,
        sites,
        stats,
    }
}

async fn test_env() -> TestEnv {
    test_env_with(ScraperConfig::default()).await
}

fn tmdb_config(base_url: String) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url,
            api_key: Some("test-key".to_owned()),
            ..TmdbConfig::default()
        }),
        ..ScraperConfig::default()
    }
}

fn title_query(keyword: &str) -> SearchQuery {
    SearchQuery {
        keyword: keyword.to_owned(),
        ..SearchQuery::default()
    }
}

fn media_query(media_id: &str, media_type: MediaType, season: Option<u32>) -> MediaSearchQuery {
    MediaSearchQuery {
        media_id: media_id.to_owned(),
        media_source: "tmdb".to_owned(),
        media_type: Some(media_type),
        season,
        ..MediaSearchQuery::default()
    }
}

// ---------------------------------------------------------------------------
// 本地 mock 站点（axum）
// ---------------------------------------------------------------------------

struct MockReply {
    status: u16,
    body: String,
    content_type: &'static str,
    delay: Duration,
    after: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl MockReply {
    fn xml(body: String) -> Self {
        Self {
            status: 200,
            body,
            content_type: "application/rss+xml; charset=utf-8",
            delay: Duration::ZERO,
            after: None,
        }
    }

    fn json(value: serde_json::Value) -> Self {
        Self {
            status: 200,
            body: value.to_string(),
            content_type: "application/json",
            delay: Duration::ZERO,
            after: None,
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            body: String::new(),
            content_type: "text/plain",
            delay: Duration::ZERO,
            after: None,
        }
    }

    fn html(body: String) -> Self {
        Self {
            status: 200,
            body,
            content_type: "text/html; charset=utf-8",
            delay: Duration::ZERO,
            after: None,
        }
    }

    fn delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// 请求处理完成后（延迟结束、响应发出前）执行的回调，用于统计并发。
    fn on_complete(mut self, callback: impl Fn() + Send + Sync + 'static) -> Self {
        self.after = Some(Arc::new(callback));
        self
    }
}

type ReplyFn = Arc<dyn Fn(&str, &str) -> MockReply + Send + Sync>;

struct MockState {
    reply: ReplyFn,
    requests: Mutex<Vec<String>>,
}

async fn mock_handler(State(state): State<Arc<MockState>>, uri: Uri) -> Response {
    let target = uri.to_string();
    let (path, query) = target
        .split_once('?')
        .map_or((target.as_str(), ""), |(path, query)| (path, query));
    if let Ok(mut requests) = state.requests.lock() {
        requests.push(target.clone());
    }
    let reply = (state.reply)(path, query);
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    if let Some(after) = reply.after.as_ref() {
        after();
    }
    let mut response = Response::new(Body::from(reply.body));
    *response.status_mut() =
        StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(reply.content_type),
    );
    response
}

struct MockServer {
    addr: SocketAddr,
    state: Arc<MockState>,
    handle: JoinHandle<()>,
}

impl MockServer {
    async fn start(reply: impl Fn(&str, &str) -> MockReply + Send + Sync + 'static) -> Self {
        let state = Arc::new(MockState {
            reply: Arc::new(reply),
            requests: Mutex::new(Vec::new()),
        });
        let app = Router::new()
            .fallback(mock_handler)
            .with_state(state.clone());
        let listener = TcpListener::bind("0.0.0.0:0")
            .await
            .expect("mock listener binds");
        let addr = listener.local_addr().expect("mock addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            addr,
            state,
            handle,
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn requests(&self) -> Vec<String> {
        self.state.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

// ---------------------------------------------------------------------------
// RSS feed 构造
// ---------------------------------------------------------------------------

struct FeedItem {
    title: String,
    description: String,
    id: u64,
    seeders: u32,
    size: u64,
    volume_factor: Option<String>,
}

impl FeedItem {
    fn new(title: &str, id: u64, seeders: u32) -> Self {
        Self {
            title: title.to_owned(),
            description: String::new(),
            id,
            seeders,
            size: 1024 * 1024,
            volume_factor: None,
        }
    }

    fn with_description(mut self, description: &str) -> Self {
        self.description = description.to_owned();
        self
    }

    fn with_volume_factor(mut self, value: &str) -> Self {
        self.volume_factor = Some(value.to_owned());
        self
    }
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
        let enclosure = format!("/download.php?id={}", item.id);
        let page = format!("/details.php?id={}", item.id);
        let volume = item
            .volume_factor
            .as_deref()
            .map(|value| format!("<volume_factor>{}</volume_factor>", xml_escape(value)))
            .unwrap_or_default();
        body.push_str(&format!(
            "<item><title>{}</title><description>{}</description><link>{}</link><guid>{}</guid><enclosure url=\"{}\" length=\"{}\" type=\"application/x-bittorrent\"/><pubDate>2024-01-01 00:00:00</pubDate><seeders>{}</seeders><peers>1</peers><grabs>2</grabs>{}</item>",
            xml_escape(&item.title),
            xml_escape(&item.description),
            xml_escape(&page),
            xml_escape(&page),
            xml_escape(&enclosure),
            item.size,
            item.seeders,
            volume
        ));
    }
    body.push_str("</channel></rss>");
    body
}

fn rss_server(
    items: Vec<FeedItem>,
    delay: Duration,
) -> impl Fn(&str, &str) -> MockReply + Send + Sync + 'static {
    let feed = feed_xml(&items);
    move |path, _query| {
        if path == "/feed.xml" {
            MockReply::xml(feed.clone()).delay(delay)
        } else if path == "/" {
            MockReply::html("<html><body>ok</body></html>".to_owned())
        } else {
            MockReply::status(404)
        }
    }
}

/// 每个 mock 站点使用唯一域名（`site.domain` 唯一索引），URL 仍使用原 host:port。
fn site_domain(name: &str) -> String {
    format!("{}.test", name.to_lowercase())
}

#[allow(clippy::too_many_arguments)]
async fn add_rss_site(
    sites: &SiteRepo,
    name: &str,
    host: &str,
    port: u16,
    pri: i64,
    filter: Option<&str>,
    timeout: i64,
) -> SiteRecord {
    let url = format!("http://{host}:{port}");
    sites
        .create(&NewSite {
            name: name.to_owned(),
            domain: site_domain(name),
            url: url.clone(),
            priority: pri,
            rss: Some(format!("{url}/feed.xml")),
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: filter.map(str::to_owned),
            note: None,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout,
            is_active: true,
        })
        .await
        .expect("site is created")
}

fn context_title(context: &omni_engine::SearchContext) -> String {
    context
        .torrent_info
        .as_ref()
        .and_then(|torrent| torrent.title.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 流式排序与站点隔离
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_yields_fast_site_results_before_slow_site_finishes() {
    let env = test_env().await;
    let fast = MockServer::start(rss_server(
        vec![
            FeedItem::new("Fast Show 2024 1080p WEB-DL 中字", 1, 40)
                .with_description("Fast release")
                .with_volume_factor("2xFree"),
        ],
        Duration::from_millis(50),
    ))
    .await;
    let slow = MockServer::start(rss_server(
        vec![FeedItem::new("Slow Show 2024 1080p WEB-DL", 2, 10)],
        Duration::from_millis(1800),
    ))
    .await;
    add_rss_site(
        &env.sites,
        "FastSite",
        "127.0.0.1",
        fast.port(),
        1,
        None,
        10,
    )
    .await;
    add_rss_site(
        &env.sites,
        "SlowSite",
        "localhost",
        slow.port(),
        2,
        None,
        10,
    )
    .await;

    let mut stream = env
        .engine
        .stream_title(title_query("Show"))
        .expect("stream builds");
    let started = Instant::now();
    match stream.next_event().await.expect("start event") {
        SearchStreamEvent::Start {
            total_sites, scope, ..
        } => {
            assert_eq!(total_sites, 2);
            assert_eq!(scope, "search");
        }
        other => panic!("expected start event, got {other:?}"),
    }

    let site_event = stream.next_event().await.expect("fast site event");
    match &site_event {
        SearchStreamEvent::Site {
            page,
            raw_count,
            elapsed_ms,
        } => {
            assert_eq!(page.site_name.as_deref(), Some("FastSite"));
            assert_eq!(*raw_count, 1);
            assert!(*elapsed_ms < 700, "fast site elapsed_ms={elapsed_ms}");
        }
        other => panic!("expected site event, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_millis(700),
        "fast site event arrived late: {:?}",
        started.elapsed()
    );

    let results_event = stream.next_event().await.expect("fast site results");
    let fast_elapsed = started.elapsed();
    match results_event {
        SearchStreamEvent::SiteResults {
            site,
            results,
            diagnostics,
        } => {
            assert_eq!(site.site_name.as_deref(), Some("FastSite"));
            assert_eq!(results.len(), 1);
            assert!(context_title(&results[0]).starts_with("Fast Show"));
            assert_eq!(diagnostics.searched_sites.len(), 1);
            assert_eq!(diagnostics.searched_sites[0].outcome, "success");
            assert_eq!(diagnostics.stage_counts.retained, 1);
        }
        other => panic!("expected site results event, got {other:?}"),
    }
    assert!(
        fast_elapsed < Duration::from_millis(700),
        "fast site results arrived late: {fast_elapsed:?}"
    );

    let slow_event = stream.next_event().await.expect("slow site event");
    let slow_elapsed = started.elapsed();
    assert!(
        slow_elapsed >= Duration::from_millis(1500),
        "slow site should not complete early: {slow_elapsed:?}"
    );
    match slow_event {
        SearchStreamEvent::Site { page, .. } => {
            assert_eq!(page.site_name.as_deref(), Some("SlowSite"));
        }
        other => panic!("expected slow site event, got {other:?}"),
    }
    match stream.next_event().await.expect("slow site results") {
        SearchStreamEvent::SiteResults { results, .. } => {
            assert!(context_title(&results[0]).starts_with("Slow Show"));
        }
        other => panic!("expected slow site results, got {other:?}"),
    }

    match stream.next_event().await.expect("done event") {
        SearchStreamEvent::Done {
            results,
            diagnostics,
            ..
        } => {
            assert_eq!(results.len(), 2);
            assert!(context_title(&results[0]).starts_with("Fast Show"));
            assert_eq!(diagnostics.version, 1);
            assert_eq!(diagnostics.scope, "search");
            assert_eq!(diagnostics.searched_sites.len(), 2);
            assert_eq!(diagnostics.stage_counts.candidates, 2);
            assert_eq!(diagnostics.stage_counts.retained, 2);
            assert_eq!(diagnostics.site_timings.len(), 2);
        }
        other => panic!("expected done event, got {other:?}"),
    }
    assert!(stream.next_event().await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_sites_are_isolated_and_reported_in_diagnostics() {
    let env = test_env().await;
    let good = MockServer::start(rss_server(
        vec![
            FeedItem::new("Show 2024 1080p WEB-DL 中字", 1, 40),
            FeedItem::new("Show 2024 720p WEBRip", 2, 10),
        ],
        Duration::ZERO,
    ))
    .await;
    let broken = MockServer::start(|path, _query| {
        if path == "/feed.xml" {
            MockReply::status(500)
        } else {
            MockReply::status(404)
        }
    })
    .await;
    let garbage = MockServer::start(|path, _query| {
        if path == "/feed.xml" {
            MockReply::xml("<not-a-feed/>".to_owned())
        } else {
            MockReply::status(404)
        }
    })
    .await;
    add_rss_site(
        &env.sites,
        "GoodSite",
        "127.0.0.1",
        good.port(),
        1,
        None,
        10,
    )
    .await;
    add_rss_site(
        &env.sites,
        "BrokenSite",
        "localhost",
        broken.port(),
        2,
        None,
        10,
    )
    .await;
    add_rss_site(
        &env.sites,
        "GarbageSite",
        "localhost",
        garbage.port(),
        3,
        None,
        10,
    )
    .await;

    let outcome = env
        .engine
        .search_title(title_query("Show"))
        .await
        .expect("search completes");
    assert_eq!(outcome.results.len(), 2);
    assert_eq!(outcome.diagnostics.searched_sites.len(), 3);
    let success_count = outcome
        .diagnostics
        .searched_sites
        .iter()
        .filter(|site| site.outcome == "success")
        .count();
    let error_count = outcome
        .diagnostics
        .searched_sites
        .iter()
        .filter(|site| site.outcome == "error")
        .count();
    assert_eq!(success_count, 1);
    assert_eq!(error_count, 2);
    assert_eq!(
        outcome
            .diagnostics
            .warnings
            .iter()
            .filter(|warning| warning.code == "provider_error")
            .count(),
        2
    );
    assert_eq!(outcome.diagnostics.site_timings.len(), 3);
    assert_eq!(outcome.diagnostics.stage_counts.candidates, 2);
    assert_eq!(outcome.diagnostics.stage_counts.retained, 2);
    assert!(outcome.results[0].score() > 0);
    assert!(outcome.results[0].score_breakdown.is_some());

    let stats = env.stats.list_all().await.expect("stats list");
    assert!(
        stats.iter().any(|stat| {
            (stat.domain == site_domain("BrokenSite") || stat.domain == site_domain("GarbageSite"))
                && stat.fail >= 1
        }),
        "failed site stat recorded"
    );
    assert!(
        stats
            .iter()
            .any(|stat| stat.domain == site_domain("GoodSite") && stat.success >= 1),
        "success site stat recorded"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_site_is_isolated_and_stat_recorded() {
    let env = test_env().await;
    let fast = MockServer::start(rss_server(
        vec![FeedItem::new("Fast Show 2024 1080p WEB-DL", 1, 20)],
        Duration::ZERO,
    ))
    .await;
    let slow = MockServer::start(rss_server(
        vec![FeedItem::new("Slow Show 2024 1080p WEB-DL", 2, 20)],
        Duration::from_secs(6),
    ))
    .await;
    add_rss_site(
        &env.sites,
        "FastSite",
        "127.0.0.1",
        fast.port(),
        1,
        None,
        10,
    )
    .await;
    // timeout=1 被钳制到 3 秒下限。
    add_rss_site(&env.sites, "SlowSite", "localhost", slow.port(), 2, None, 1).await;

    let started = Instant::now();
    let mut stream = env
        .engine
        .stream_title(title_query("Show"))
        .expect("stream builds");
    let mut slow_error: Option<String> = None;
    let mut done = None;
    while let Some(event) = stream.next_event().await {
        match event {
            SearchStreamEvent::Site { page, .. } => {
                if page.site_name.as_deref() == Some("SlowSite") {
                    slow_error = page.error.clone();
                }
            }
            SearchStreamEvent::Done {
                results,
                diagnostics,
                ..
            } => {
                done = Some((results, diagnostics));
            }
            _ => {}
        }
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(2900) && elapsed < Duration::from_secs(5),
        "timeout should fire near the 3s clamp, took {elapsed:?}"
    );
    let (results, diagnostics) = done.expect("done event");
    assert_eq!(results.len(), 1);
    assert!(context_title(&results[0]).starts_with("Fast Show"));
    let slow = diagnostics
        .searched_sites
        .iter()
        .find(|site| site.site_name == "SlowSite")
        .expect("slow site diagnostic");
    assert_eq!(slow.outcome, "error");
    assert_eq!(slow_error.as_deref(), Some("timeout"));

    let stats = env.stats.list_all().await.expect("stats list");
    assert!(
        stats
            .iter()
            .any(|stat| stat.domain == site_domain("SlowSite") && stat.fail >= 1),
        "engine timeout records a failed stat"
    );
}

// ---------------------------------------------------------------------------
// 站点过滤
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn site_filter_excludes_matching_titles_and_invalid_filter_is_ignored() {
    let env = test_env().await;
    let server = MockServer::start(rss_server(
        vec![
            FeedItem::new("Show 2024 1080p CAM", 1, 5),
            FeedItem::new("Show 2024 1080p WEB-DL", 2, 5),
        ],
        Duration::ZERO,
    ))
    .await;
    let site = add_rss_site(
        &env.sites,
        "FilterSite",
        "127.0.0.1",
        server.port(),
        1,
        Some("CAM"),
        10,
    )
    .await;

    let outcome = env
        .engine
        .search_title(title_query("Show"))
        .await
        .expect("search completes");
    assert_eq!(outcome.results.len(), 1);
    assert!(context_title(&outcome.results[0]).contains("WEB-DL"));
    assert!(
        outcome
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "site_filter" && reason.count == 1)
    );
    assert_eq!(outcome.diagnostics.stage_counts.candidates, 2);
    assert_eq!(outcome.diagnostics.stage_counts.retained, 1);

    let patch = SitePatch {
        filter: Some(Some("(".to_owned())),
        ..SitePatch::default()
    };
    env.sites
        .update(site.id, &patch)
        .await
        .expect("update ok")
        .expect("site exists");
    let outcome = env
        .engine
        .search_title(title_query("Show"))
        .await
        .expect("search completes");
    assert_eq!(outcome.results.len(), 2);
    assert!(
        outcome.diagnostics.warnings.iter().any(
            |warning| warning.code == "site_filter_invalid" && warning.site_id == Some(site.id)
        )
    );
    assert!(
        !outcome
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "site_filter")
    );

    let patch = SitePatch {
        filter: Some(Some("a".repeat(70_000))),
        ..SitePatch::default()
    };
    env.sites
        .update(site.id, &patch)
        .await
        .expect("update ok")
        .expect("site exists");
    let outcome = env
        .engine
        .search_title(title_query("Show"))
        .await
        .expect("search completes");
    assert_eq!(outcome.results.len(), 2);
    assert!(
        outcome
            .diagnostics
            .warnings
            .iter()
            .any(|warning| warning.code == "site_filter_invalid")
    );
}

/// 解码查询串里的一个参数（application/x-www-form-urlencoded，`+` 视为空格）。
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| percent_decode(value))
    })
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                match hex.and_then(|value| u8::from_str_radix(value, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    None => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 媒体精确搜索
// ---------------------------------------------------------------------------

fn tmdb_server() -> impl Fn(&str, &str) -> MockReply + Send + Sync + 'static {
    move |path, _query| match path {
        "/movie/550" => MockReply::json(json!({
            "id": 550,
            "title": "Fight Club",
            "original_title": "Fight Club",
            "release_date": "1999-10-15",
            "imdb_id": "tt0137523",
            "poster_path": "/poster.jpg",
            "backdrop_path": "/backdrop.jpg",
            "overview": "A ticking-time-bomb insomniac."
        })),
        "/tv/1396" => MockReply::json(json!({
            "id": 1396,
            "name": "Breaking Bad",
            "original_name": "Breaking Bad",
            "first_air_date": "2008-01-20",
            "imdb_id": "tt0903747",
            "seasons": [
                {"season_number": 1, "air_date": "2008-01-20", "name": "Season 1", "episode_count": 7},
                {"season_number": 5, "air_date": "2012-07-15", "name": "Season 5", "episode_count": 16}
            ]
        })),
        "/movie/603" => MockReply::json(json!({
            "id": 603,
            "title": "黑客帝国",
            "original_title": "The Matrix",
            "release_date": "1999-03-30",
            "imdb_id": "tt0133093",
            "poster_path": "/matrix.jpg"
        })),
        "/search/movie" => MockReply::json(json!({
            "page": 1,
            "total_pages": 1,
            "total_results": 1,
            "results": [{
                "id": 550,
                "title": "Fight Club",
                "original_title": "Fight Club",
                "release_date": "1999-10-15",
                "media_type": "movie"
            }]
        })),
        "/search/tv" => MockReply::json(json!({
            "page": 1,
            "total_pages": 1,
            "total_results": 1,
            "results": [{
                "id": 1396,
                "name": "Breaking Bad",
                "original_name": "Breaking Bad",
                "first_air_date": "2008-01-20",
                "media_type": "tv"
            }]
        })),
        "/search/multi" => MockReply::json(json!({
            "page": 1,
            "total_pages": 1,
            "total_results": 1,
            "results": [{
                "id": 550,
                "title": "Fight Club",
                "original_title": "Fight Club",
                "release_date": "1999-10-15",
                "media_type": "movie"
            }]
        })),
        _ => MockReply::status(404),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_search_matches_title_year_imdb_and_returns_all_matches() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![
            FeedItem::new("Fight Club 1999 1080p BluRay 中字", 1, 30),
            FeedItem::new("Fight Club 2004 1080p WEB-DL", 2, 20),
            FeedItem::new("Fight Club 1999 1080p WEB-DL 国语", 3, 20),
            FeedItem::new("Fight Club 1998 720p WEBRip", 4, 10),
            FeedItem::new("Fight Club 1999 tt0137523 2160p Remux", 5, 5),
            FeedItem::new("Other Movie 1999 1080p WEB-DL", 6, 10),
            FeedItem::new("Fight Club 1999 1080p tt9999999", 7, 10),
            FeedItem::new("Fight Club 2001 1080p WEB-DL", 8, 10),
        ],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "MovieSite",
        "127.0.0.1",
        site.port(),
        1,
        None,
        10,
    )
    .await;

    // 引擎返回全部匹配结果；分页由 server 负责（total_results = 全部匹配数）。
    let first = env
        .engine
        .search_media(media_query("550", MediaType::Movie, None))
        .await
        .expect("media search");
    assert_eq!(first.results.len(), 4);
    assert_eq!(first.total_results, 4);
    assert_eq!(first.diagnostics.stage_counts.retained, 4);
    assert!(
        !first
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "page_slice"),
        "media search must not slice pages in the engine: {:?}",
        first.diagnostics.rejection_reasons
    );

    let top = &first.results[0];
    assert_eq!(top.match_status.as_deref(), Some("matched"));
    assert!(top.media_info_is_target);
    assert_eq!(
        top.media_info.as_ref().map(|media| media.title.as_str()),
        Some("Fight Club")
    );
    assert_eq!(
        top.media_info.as_ref().map(|media| media.source.as_str()),
        Some("tmdb")
    );
    assert_eq!(
        top.media_info.as_ref().and_then(|media| media.tmdb_id),
        Some(550)
    );
    assert_eq!(top.resource_source, "search");
    assert!(top.score() > 0);

    let outcome = env
        .engine
        .search_media(media_query("550", MediaType::Movie, None))
        .await
        .expect("media search");
    assert_eq!(outcome.results.len(), 4);
    let titles: Vec<String> = outcome.results.iter().map(context_title).collect();
    assert!(titles.iter().any(|title| title.contains("BluRay 中字")));
    assert!(titles.iter().any(|title| title.contains("WEB-DL 国语")));
    assert!(titles.iter().any(|title| title.contains("1998 720p")));
    assert!(titles.iter().any(|title| title.contains("tt0137523")));
    assert!(!titles.iter().any(|title| title.contains("2004")));
    assert!(!titles.iter().any(|title| title.contains("Other Movie")));
    assert!(!titles.iter().any(|title| title.contains("tt9999999")));
    assert!(!titles.iter().any(|title| title.contains("2001")));

    let reasons: Vec<&str> = outcome
        .diagnostics
        .rejection_reasons
        .iter()
        .map(|reason| reason.code.as_str())
        .collect();
    assert!(reasons.contains(&"year_mismatch"), "reasons: {reasons:?}");
    assert!(reasons.contains(&"title_mismatch"), "reasons: {reasons:?}");
    assert!(reasons.contains(&"imdb_mismatch"), "reasons: {reasons:?}");
    assert_eq!(outcome.diagnostics.stage_counts.candidates, 8);
    assert_eq!(outcome.diagnostics.stage_counts.retained, 4);

    for result in &outcome.results {
        assert_eq!(result.match_status.as_deref(), Some("matched"));
        assert!(result.media_info_is_target);
        assert!(result.score_breakdown.is_some());
    }
    let imdb_result = outcome
        .results
        .iter()
        .find(|result| context_title(result).contains("tt0137523"))
        .expect("imdb matched result");
    assert_eq!(imdb_result.match_reason.as_deref(), Some("imdb_match"));
    let title_result = outcome
        .results
        .iter()
        .find(|result| context_title(result).contains("BluRay 中字"))
        .expect("title matched result");
    assert_eq!(title_result.match_reason.as_deref(), Some("title_equal"));

    let requests = site.requests();
    assert!(
        requests
            .iter()
            .any(|uri| uri.contains("q=Fight%20Club") || uri.contains("q=Fight+Club")),
        "keyword should be the media title: {requests:?}"
    );
    // 一次性媒体搜索同样记录最近搜索上下文（参数含 media_source / media_id）。
    let mut cached_query = media_query("550", MediaType::Movie, None);
    cached_query.user_id = Some(42);
    let cached_outcome = env
        .engine
        .search_media(cached_query)
        .await
        .expect("media search with user");
    let last = env
        .engine
        .result_cache()
        .get(42)
        .expect("media search last context cached");
    assert_eq!(last.params["media_source"], json!("tmdb"));
    assert_eq!(last.params["media_id"], json!("550"));
    assert_eq!(last.params["media_type"], json!("movie"));
    assert!(last.params.get("music_type").is_none());
    assert!(last.params.get("manual_paging").is_none());
    assert_eq!(last.results.len(), cached_outcome.results.len());
    assert!(last.diagnostics.is_some());

    // 站点种子缓存应包含每个站点上下文（含被目标匹配拒绝的候选）。
    let cached = env.engine.torrent_cache().list(None, None, false);
    assert_eq!(cached.count, 8);
    assert_eq!(cached.sites, 1);
    assert_eq!(cached.data.len(), 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn site_page_and_media_type_flow_to_the_site_indexer() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let html = r#"<!DOCTYPE html>
<html><body>
<table class="torrents">
  <tbody>
    <tr class="colhead"><td>Type</td><td>Name</td><td>Size</td></tr>
    <tr>
      <td class="rowfollow"><a href="?cat=401">Movies</a></td>
      <td class="rowfollow"><a href="details.php?id=42" title="Fight Club 1999 1080p">Fight Club 1999 1080p</a></td>
      <td class="rowfollow"><a href="download.php?id=42">Download</a></td>
      <td class="rowfollow">1.5 GB</td>
      <td class="rowfollow">12</td>
      <td class="rowfollow">3</td>
      <td class="rowfollow">45</td>
      <td class="rowfollow">2024-05-01 10:00:00</td>
    </tr>
  </tbody>
</table>
</body></html>"#;
    let server = MockServer::start(move |path, _query| {
        if path == "/torrents.php" {
            MockReply::html(html.to_owned())
        } else {
            MockReply::status(404)
        }
    })
    .await;
    let url = format!("http://127.0.0.1:{}", server.port());
    let site = env
        .sites
        .create(&NewSite {
            name: "PagedSite".to_owned(),
            domain: site_domain("PagedSite"),
            url,
            priority: 1,
            rss: None,
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note: Some(json!({
                "schema": "nexusphp",
                "search_path": "/torrents.php?search={keyword}&page={page}&mtype={mtype}",
            })),
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 10,
            is_active: true,
        })
        .await
        .expect("site is created");

    // 标题搜索：site_page 原样传给索引器（内部 0-based + page_base 1 → page=3）。
    let outcome = env
        .engine
        .search_title(SearchQuery {
            keyword: "Fight Club".to_owned(),
            site_page: 2,
            ..SearchQuery::default()
        })
        .await
        .expect("title search");
    assert_eq!(outcome.results.len(), 1);
    assert_eq!(context_title(&outcome.results[0]), "Fight Club 1999 1080p");
    assert!(
        server.requests().iter().any(|uri| uri.contains("page=3")),
        "title site_page=2 must map to page=3: {:?}",
        server.requests()
    );

    // 媒体搜索：使用 media query 的 site_page，并下发规范英文 media type。
    let outcome = env
        .engine
        .search_media(MediaSearchQuery {
            site_page: 1,
            ..media_query("550", MediaType::Movie, None)
        })
        .await
        .expect("media search");
    assert_eq!(outcome.results.len(), 1);
    assert!(
        server
            .requests()
            .iter()
            .any(|uri| uri.contains("page=2") && uri.contains("mtype=movie")),
        "media site_page=1 must map to page=2 with mtype=movie: {:?}",
        server.requests()
    );

    // browse_site 的 MediaType 以规范英文 as_str() 传给站点索引器。
    let browsed = env
        .engine
        .browse_site(site.id, Some("Fight Club"), Some(MediaType::Movie), None, 4)
        .await
        .expect("browse works");
    assert_eq!(browsed.len(), 1);
    assert!(
        server
            .requests()
            .iter()
            .any(|uri| uri.contains("page=5") && uri.contains("mtype=movie")),
        "browse page=4 must map to page=5 with mtype=movie: {:?}",
        server.requests()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_search_tv_uses_season_keyword_and_exact_season_match() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![
            FeedItem::new("Breaking Bad S01E01 1080p WEB-DL", 1, 30),
            FeedItem::new("Breaking Bad S02E01 1080p WEB-DL", 2, 20),
            FeedItem::new("Breaking Bad 1080p Complete Series", 3, 10),
            FeedItem::new("Breaking Bad S01 2008 720p", 4, 10),
        ],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(&env.sites, "TvSite", "127.0.0.1", site.port(), 1, None, 10).await;

    let outcome = env
        .engine
        .search_media(media_query("1396", MediaType::Tv, Some(1)))
        .await
        .expect("media search");
    let titles: Vec<String> = outcome.results.iter().map(context_title).collect();
    assert!(titles.iter().any(|title| title.contains("S01E01")));
    assert!(titles.iter().any(|title| title.contains("S01 2008")));
    assert!(!titles.iter().any(|title| title.contains("S02E01")));
    assert!(
        outcome
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "season_mismatch" && reason.count == 1)
    );
    // 有名称但没有季信息的候选被 omni-meta 归为 Movie → 与电视剧目标类型不符。
    assert!(!titles.iter().any(|title| title.contains("Complete Series")));
    assert!(
        outcome
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "media_type_mismatch" && reason.count == 1),
        "reasons: {:?}",
        outcome.diagnostics.rejection_reasons
    );

    let s01 = outcome
        .results
        .iter()
        .find(|result| context_title(result).contains("S01E01"))
        .expect("season 1 result");
    assert_eq!(s01.match_status.as_deref(), Some("matched"));

    let requests = site.requests();
    assert!(
        requests
            .iter()
            .any(|uri| uri.contains("q=Breaking+Bad+S01")
                || uri.contains("q=Breaking%20Bad%20S01")),
        "TV keyword should include season: {requests:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_search_candidate_matches_respect_include_candidates() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![
            FeedItem::new("Fight Club 1999 1080p WEB-DL", 1, 20),
            FeedItem::new("Fight Club Documentary 1999 1080p WEB-DL", 2, 10),
        ],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "CandidateSite",
        "127.0.0.1",
        site.port(),
        1,
        None,
        10,
    )
    .await;

    let with_candidates = env
        .engine
        .search_media(media_query("550", MediaType::Movie, None))
        .await
        .expect("media search");
    let candidate = with_candidates
        .results
        .iter()
        .find(|result| context_title(result).contains("Documentary"))
        .expect("candidate result");
    assert_eq!(candidate.match_status.as_deref(), Some("candidate"));
    assert!(candidate.media_info_is_target);

    let mut exclude = media_query("550", MediaType::Movie, None);
    exclude.include_candidates = false;
    let without = env
        .engine
        .search_media(exclude)
        .await
        .expect("media search without candidates");
    assert_eq!(without.results.len(), 1);
    assert_eq!(without.total_results, 1);
    assert!(
        without
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "candidate_excluded" && reason.count == 1),
        "reasons: {:?}",
        without.diagnostics.rejection_reasons
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_search_rejects_invalid_query() {
    let env = test_env().await;
    let error = env
        .engine
        .search_media(MediaSearchQuery {
            media_source: "tmdb".to_owned(),
            media_id: String::new(),
            ..MediaSearchQuery::default()
        })
        .await
        .expect_err("empty media id must fail");
    assert!(matches!(error, SearchError::InvalidQuery(_)));
    let error = env
        .engine
        .search_media(MediaSearchQuery {
            media_source: " ".to_owned(),
            media_id: "550".to_owned(),
            ..MediaSearchQuery::default()
        })
        .await
        .expect_err("empty media source must fail");
    assert!(matches!(error, SearchError::InvalidQuery(_)));
    assert!(
        env.engine
            .stream_media(MediaSearchQuery::default())
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// 解析器 500 条上限
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parser_caps_site_page_at_500_items() {
    let env = test_env().await;
    let items: Vec<FeedItem> = (0..520)
        .map(|index| {
            FeedItem::new(
                &format!("Cap Show {index} 2024 1080p WEB-DL"),
                index + 1,
                10,
            )
        })
        .collect();
    let server = MockServer::start(rss_server(items, Duration::ZERO)).await;
    add_rss_site(
        &env.sites,
        "CapSite",
        "127.0.0.1",
        server.port(),
        1,
        None,
        30,
    )
    .await;

    let mut stream = env
        .engine
        .stream_title(title_query("Cap Show"))
        .expect("stream builds");
    let mut can_continue = false;
    let mut done = None;
    while let Some(event) = stream.next_event().await {
        match event {
            SearchStreamEvent::Site {
                page, raw_count, ..
            } => {
                assert_eq!(raw_count, 500);
                can_continue = page.can_continue;
            }
            SearchStreamEvent::Done {
                results,
                diagnostics,
                ..
            } => {
                done = Some((results, diagnostics));
            }
            _ => {}
        }
    }
    let (results, diagnostics) = done.expect("done event");
    assert_eq!(results.len(), 500);
    assert!(can_continue, "truncated page should allow continuing");
    assert_eq!(diagnostics.stage_counts.candidates, 500);
    assert_eq!(diagnostics.stage_counts.retained, 500);
    assert_eq!(diagnostics.searched_sites[0].raw_count, 500);
    assert!(
        !diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "duplicate")
    );
}

// ---------------------------------------------------------------------------
// 取消 / drop
// ---------------------------------------------------------------------------

struct SlowTcpServer {
    addr: SocketAddr,
    started: oneshot::Receiver<()>,
    closed: oneshot::Receiver<()>,
    handle: JoinHandle<()>,
}

async fn start_slow_tcp() -> SlowTcpServer {
    let listener = TcpListener::bind("0.0.0.0:0")
        .await
        .expect("tcp listener binds");
    let addr = listener.local_addr().expect("tcp addr");
    let (started_tx, started_rx) = oneshot::channel();
    let (closed_tx, closed_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        let Ok((mut socket, _peer)) = listener.accept().await else {
            return;
        };
        let mut buffer = [0u8; 4096];
        let mut request = Vec::new();
        loop {
            match socket.read(&mut buffer).await {
                Ok(0) => return,
                Ok(read) => {
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => return,
            }
        }
        let _ = started_tx.send(());
        // 不响应请求：等待客户端断开（EOF）即证明在途 future 被丢弃并关闭连接。
        loop {
            match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => {
                    let _ = closed_tx.send(());
                    return;
                }
                Ok(_) => {}
            }
        }
    });
    SlowTcpServer {
        addr,
        started: started_rx,
        closed: closed_rx,
        handle,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_stream_cancels_inflight_site_requests() {
    let env = test_env().await;
    let fast = MockServer::start(rss_server(
        vec![FeedItem::new("Fast Show 2024 1080p WEB-DL", 1, 20)],
        Duration::ZERO,
    ))
    .await;
    let slow = start_slow_tcp().await;
    add_rss_site(
        &env.sites,
        "FastSite",
        "127.0.0.1",
        fast.port(),
        1,
        None,
        30,
    )
    .await;
    add_rss_site(
        &env.sites,
        "SlowSite",
        "127.0.0.1",
        slow.addr.port(),
        2,
        None,
        30,
    )
    .await;

    let mut stream = env
        .engine
        .stream_title(title_query("Show"))
        .expect("stream builds");
    match stream.next_event().await.expect("start event") {
        SearchStreamEvent::Start { total_sites, .. } => assert_eq!(total_sites, 2),
        other => panic!("expected start event, got {other:?}"),
    }
    // 等待 fast 站点完成（此时 slow 请求已发出并在途）。
    let event = stream.next_event().await.expect("site event");
    assert!(matches!(event, SearchStreamEvent::Site { .. }));
    tokio::time::timeout(Duration::from_secs(2), slow.started)
        .await
        .expect("slow request should have started")
        .expect("started signal");
    drop(stream);
    tokio::time::timeout(Duration::from_secs(2), slow.closed)
        .await
        .expect("dropping the stream must close the in-flight connection")
        .expect("closed signal");
    slow.handle.abort();
}

// ---------------------------------------------------------------------------
// 结果缓存 / 浏览 / 站点测试 / 站点子集
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_stores_last_context_for_user() {
    let env = test_env().await;
    let server = MockServer::start(rss_server(
        vec![FeedItem::new("Show 2024 1080p WEB-DL", 1, 20)],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "CacheSite",
        "127.0.0.1",
        server.port(),
        1,
        None,
        10,
    )
    .await;

    let outcome = env
        .engine
        .search_title(SearchQuery {
            keyword: "Show".to_owned(),
            user_id: Some(7),
            ..SearchQuery::default()
        })
        .await
        .expect("search completes");
    let last = env
        .engine
        .result_cache()
        .get(7)
        .expect("last context cached");
    assert_eq!(last.results.len(), outcome.results.len());
    assert_eq!(last.params["keyword"], json!("Show"));
    assert_eq!(
        last.diagnostics.as_ref().map(|d| d.search_id.clone()),
        Some(outcome.search_id.clone())
    );
    assert!(env.engine.result_cache().get(8).is_none());

    let _ = env
        .engine
        .search_title(title_query("Show"))
        .await
        .expect("search without user");
    assert!(env.engine.result_cache().get(8).is_none());
    assert!(env.engine.result_cache().get(7).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browse_site_test_site_and_not_found() {
    let env = test_env().await;
    let server = MockServer::start(rss_server(
        vec![
            FeedItem::new("Browse Show 2024 1080p WEB-DL", 1, 20),
            FeedItem::new("Browse Show 2024 720p HDTV", 2, 5),
        ],
        Duration::ZERO,
    ))
    .await;
    let site = add_rss_site(
        &env.sites,
        "BrowseSite",
        "127.0.0.1",
        server.port(),
        1,
        None,
        10,
    )
    .await;

    let contexts = env
        .engine
        .browse_site(site.id, None, None, None, 0)
        .await
        .expect("browse works");
    assert_eq!(contexts.len(), 2);
    assert!(contexts[0].score() >= contexts[1].score());
    assert!(
        contexts
            .iter()
            .all(|context| context.match_status.is_none())
    );
    assert!(contexts.iter().all(|context| context.media_info.is_none()));
    assert!(
        contexts
            .iter()
            .all(|context| context.score_breakdown.is_some())
    );
    assert_eq!(env.engine.torrent_cache().list(None, None, false).count, 2);

    let missing = env
        .engine
        .browse_site(99_999, None, None, None, 0)
        .await
        .expect_err("missing site must error");
    assert!(matches!(missing, SearchError::NotFound(_)));

    let tested = env.engine.test_site(site.id).await.expect("test site");
    assert!(tested.ok, "site should be reachable: {}", tested.message);
    let missing = env
        .engine
        .test_site(99_999)
        .await
        .expect_err("missing site must error");
    assert!(matches!(missing, SearchError::NotFound(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn site_ids_subset_and_inactive_sites_are_respected() {
    let env = test_env().await;
    let first = MockServer::start(rss_server(
        vec![FeedItem::new("Show First 2024 1080p WEB-DL", 1, 20)],
        Duration::ZERO,
    ))
    .await;
    let second = MockServer::start(rss_server(
        vec![FeedItem::new("Show Second 2024 1080p WEB-DL", 2, 20)],
        Duration::ZERO,
    ))
    .await;
    let inactive = MockServer::start(rss_server(
        vec![FeedItem::new("Show Inactive 2024 1080p WEB-DL", 3, 20)],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "FirstSite",
        "127.0.0.1",
        first.port(),
        1,
        None,
        10,
    )
    .await;
    let second_site = add_rss_site(
        &env.sites,
        "SecondSite",
        "localhost",
        second.port(),
        2,
        None,
        10,
    )
    .await;
    let inactive_site = add_rss_site(
        &env.sites,
        "InactiveSite",
        "localhost",
        inactive.port(),
        3,
        None,
        10,
    )
    .await;
    env.sites
        .update(
            inactive_site.id,
            &SitePatch {
                is_active: Some(false),
                ..SitePatch::default()
            },
        )
        .await
        .expect("update ok")
        .expect("site exists");

    let all = env
        .engine
        .search_title(title_query("Show"))
        .await
        .expect("search completes");
    assert_eq!(all.results.len(), 2);
    assert_eq!(all.diagnostics.searched_sites.len(), 2);
    assert!(
        !all.results
            .iter()
            .any(|context| context_title(context).contains("Inactive"))
    );

    let subset = env
        .engine
        .search_title(SearchQuery {
            keyword: "Show".to_owned(),
            site_ids: Some(vec![second_site.id]),
            ..SearchQuery::default()
        })
        .await
        .expect("subset search completes");
    assert_eq!(subset.results.len(), 1);
    assert!(context_title(&subset.results[0]).contains("Second"));
    assert_eq!(subset.diagnostics.searched_sites.len(), 1);

    let empty = env
        .engine
        .search_title(SearchQuery {
            keyword: "Show".to_owned(),
            site_ids: Some(Vec::new()),
            ..SearchQuery::default()
        })
        .await
        .expect("empty subset completes");
    assert!(empty.results.is_empty());
    assert_eq!(empty.diagnostics.searched_sites.len(), 0);
    assert_eq!(empty.diagnostics.stage_counts.candidates, 0);
}

// ---------------------------------------------------------------------------
// 种子重新识别
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reidentify_torrent_supports_explicit_and_recognized_identity() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![FeedItem::new("Fight Club 1999 1080p BluRay 中字", 1, 30)],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "MovieSite",
        "127.0.0.1",
        site.port(),
        1,
        None,
        10,
    )
    .await;

    env.engine
        .search_title(title_query("Fight Club"))
        .await
        .expect("search completes");
    let listed = env.engine.torrent_cache().list(None, None, false);
    assert_eq!(listed.count, 1);
    let item = &listed.data[0];
    let domain = item.domain.clone();
    let hash = item.hash.clone();
    assert_eq!(domain, site_domain("MovieSite"));

    // 显式身份：直接调用 TMDB detail。
    let data = env
        .engine
        .reidentify_torrent(&domain, &hash, Some(("tmdb".to_owned(), "550".to_owned())))
        .await
        .expect("reidentify ok")
        .expect("entry exists");
    assert_eq!(data.media_source.as_deref(), Some("tmdb"));
    assert_eq!(data.media_id.as_deref(), Some("550"));
    assert_eq!(data.media_name.as_deref(), Some("Fight Club"));
    assert_eq!(data.media_year.as_deref(), Some("1999"));
    assert_eq!(data.media_type, Some(MediaType::Movie));
    let listed = env.engine.torrent_cache().list(None, None, false);
    assert_eq!(listed.data[0].media_source.as_deref(), Some("tmdb"));
    assert_eq!(listed.data[0].media_id.as_deref(), Some("550"));
    assert_eq!(listed.data[0].hash, hash);

    // 缺失条目。
    let missing = env
        .engine
        .reidentify_torrent(&domain, "does-not-exist", None)
        .await
        .expect("missing entry is not an error");
    assert!(missing.is_none());

    // 显式身份不完整。
    let invalid = env
        .engine
        .reidentify_torrent(&domain, &hash, Some(("tmdb".to_owned(), " ".to_owned())))
        .await
        .expect_err("incomplete explicit identity must fail");
    assert!(matches!(invalid, SearchError::InvalidQuery(_)));

    // 无显式身份：重新 recognize_title + recognize_media（TMDB 搜索命中）。
    let data = env
        .engine
        .reidentify_torrent(&domain, &hash, None)
        .await
        .expect("reidentify ok")
        .expect("entry exists");
    assert_eq!(data.media_source.as_deref(), Some("tmdb"));
    assert_eq!(data.media_id.as_deref(), Some("550"));
    assert_eq!(data.media_type, Some(MediaType::Movie));
    let listed = env.engine.torrent_cache().list(None, None, false);
    assert_eq!(listed.data[0].media_source.as_deref(), Some("tmdb"));
    assert_eq!(listed.data[0].media_type, Some(MediaType::Movie));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reidentify_torrent_clears_empty_detail_cache() {
    let empty_detail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let detail_hits = Arc::new(AtomicUsize::new(0));
    let base = tmdb_server();
    let tmdb = MockServer::start({
        let empty_detail = Arc::clone(&empty_detail);
        let detail_hits = Arc::clone(&detail_hits);
        move |path, query| {
            if path == "/movie/550" {
                detail_hits.fetch_add(1, Ordering::SeqCst);
                if empty_detail.load(Ordering::SeqCst) {
                    MockReply::json(json!({"id": 550}))
                } else {
                    MockReply::json(json!({
                        "id": 550,
                        "title": "Fight Club",
                        "original_title": "Fight Club",
                        "release_date": "1999-10-15"
                    }))
                }
            } else {
                base(path, query)
            }
        }
    })
    .await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![FeedItem::new("Fight Club 1999 1080p BluRay 中字", 1, 30)],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "ReidentifySite",
        "127.0.0.1",
        site.port(),
        1,
        None,
        10,
    )
    .await;

    env.engine
        .search_title(title_query("Fight Club"))
        .await
        .expect("search completes");
    let listed = env.engine.torrent_cache().list(None, None, false);
    assert_eq!(listed.count, 1);
    let domain = listed.data[0].domain.clone();
    let hash = listed.data[0].hash.clone();

    let explicit = Some(("tmdb".to_owned(), "550".to_owned()));
    let first = env
        .engine
        .reidentify_torrent(&domain, &hash, explicit.clone())
        .await
        .expect("reidentify ok")
        .expect("entry exists");
    assert_eq!(first.media_id.as_deref(), Some("550"));
    assert_eq!(detail_hits.load(Ordering::SeqCst), 1);

    let invalid = env
        .engine
        .reidentify_torrent(&domain, &hash, Some(("tmdb".to_owned(), " ".to_owned())))
        .await
        .expect_err("incomplete explicit identity must fail");
    assert!(matches!(invalid, SearchError::InvalidQuery(_)));

    empty_detail.store(false, Ordering::SeqCst);
    let still_cached = env
        .scraper
        .detail("tmdb", "550", None)
        .await
        .expect("cached empty detail");
    assert!(
        still_cached.title.trim().is_empty(),
        "validation failure must not clear the cache"
    );
    assert_eq!(detail_hits.load(Ordering::SeqCst), 1);

    let second = env
        .engine
        .reidentify_torrent(&domain, &hash, explicit)
        .await
        .expect("reidentify ok")
        .expect("entry exists");
    assert_eq!(second.media_name.as_deref(), Some("Fight Club"));
    assert_eq!(
        detail_hits.load(Ordering::SeqCst),
        2,
        "manual reidentify must clear empty L1 and refetch detail"
    );
}

// ---------------------------------------------------------------------------
// 红队契约回归：prepare 流 / 懒加载错误事件 / 分页 / 多关键词 / 调度上限
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_title_stream_uses_preloaded_sites_after_deletion() {
    let env = test_env().await;
    let server = MockServer::start(rss_server(
        vec![FeedItem::new("Prepared Show 2024 1080p WEB-DL", 1, 10)],
        Duration::ZERO,
    ))
    .await;
    let site = add_rss_site(
        &env.sites,
        "PreparedSite",
        "127.0.0.1",
        server.port(),
        1,
        None,
        10,
    )
    .await;

    let mut stream = env
        .engine
        .prepare_title_stream(title_query("Prepared Show"))
        .await
        .expect("prepared stream builds");
    assert!(
        env.sites.delete(site.id).await.expect("site deleted"),
        "fixture site exists"
    );

    let mut start_total = None;
    let mut done = None;
    while let Some(event) = stream.next_event().await {
        match event {
            SearchStreamEvent::Start { total_sites, .. } => start_total = Some(total_sites),
            SearchStreamEvent::Done {
                results,
                diagnostics,
                ..
            } => done = Some((results, diagnostics)),
            _ => {}
        }
    }
    assert_eq!(start_total, Some(1));
    let (results, diagnostics) = done.expect("done event");
    assert_eq!(results.len(), 1);
    assert_eq!(diagnostics.searched_sites.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_media_stream_validates_and_resolves_before_returning() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;

    let invalid = env
        .engine
        .prepare_media_stream(MediaSearchQuery {
            media_source: "tmdb".to_owned(),
            media_id: " ".to_owned(),
            ..MediaSearchQuery::default()
        })
        .await;
    assert!(matches!(invalid, Err(SearchError::InvalidQuery(_))));

    let missing = env
        .engine
        .prepare_media_stream(media_query("999", MediaType::Movie, None))
        .await;
    assert!(matches!(missing, Err(SearchError::NotFound(_))));

    let mut stream = env
        .engine
        .prepare_media_stream(media_query("550", MediaType::Movie, None))
        .await
        .expect("prepared media stream builds");
    match stream.next_event().await.expect("start event") {
        SearchStreamEvent::Start { total_sites, .. } => assert_eq!(total_sites, 0),
        other => panic!("expected start event, got {other:?}"),
    }
    match stream.next_event().await.expect("done event") {
        SearchStreamEvent::Done { results, .. } => assert!(results.is_empty()),
        other => panic!("expected done event, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_media_stream_reports_terminal_error_event() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;

    let mut stream = env
        .engine
        .stream_media(media_query("999", MediaType::Movie, None))
        .expect("stream builds lazily");
    match stream.next_event().await.expect("error event") {
        SearchStreamEvent::Error { code, .. } => assert_eq!(code, "not_found"),
        other => panic!("expected terminal error event, got {other:?}"),
    }
    assert!(
        stream.next_event().await.is_none(),
        "stream ends after error"
    );
    assert!(matches!(
        stream.take_init_error(),
        Some(SearchError::NotFound(_))
    ));

    let error = env
        .engine
        .search_media(media_query("999", MediaType::Movie, None))
        .await
        .expect_err("eager media search resolves detail first");
    assert!(matches!(error, SearchError::NotFound(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_keywords_follow_site_language_and_fallback() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let zh = MockServer::start(keyword_rss_server(vec![(
        "黑客帝国",
        FeedItem::new("黑客帝国 1999 1080p WEB-DL", 1, 20),
    )]))
    .await;
    let en = MockServer::start(keyword_rss_server(vec![(
        "The Matrix",
        FeedItem::new("The Matrix 1999 1080p WEB-DL", 2, 20),
    )]))
    .await;
    let fallback = MockServer::start(keyword_rss_server(vec![(
        "The Matrix",
        FeedItem::new("The Matrix 1999 1080p BluRay", 3, 20),
    )]))
    .await;

    let zh_site = add_rss_site(&env.sites, "ZhSite", "127.0.0.1", zh.port(), 1, None, 10).await;
    let en_site = add_rss_site(&env.sites, "EnSite", "127.0.0.1", en.port(), 2, None, 10).await;
    let fb_site = add_rss_site(
        &env.sites,
        "FallbackSite",
        "127.0.0.1",
        fallback.port(),
        3,
        None,
        10,
    )
    .await;
    for (site, language) in [(&zh_site, "zh"), (&en_site, "en")] {
        env.sites
            .update(
                site.id,
                &SitePatch {
                    note: Some(Some(json!({ "language": language }))),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("note updated")
            .expect("site exists");
    }
    let _ = fb_site;

    let outcome = env
        .engine
        .search_media(media_query("603", MediaType::Movie, None))
        .await
        .expect("media search");
    assert_eq!(
        outcome.results.len(),
        3,
        "all three sites should yield a match"
    );
    assert_eq!(
        outcome
            .diagnostics
            .searched_sites
            .iter()
            .filter(|site| site.outcome == "success")
            .count(),
        3
    );

    let keywords = |requests: &[String]| -> Vec<String> {
        requests
            .iter()
            .filter_map(|uri| uri.split_once('?').map(|(_, query)| query))
            .filter_map(|query| query_param(query, "q"))
            .collect()
    };
    // 中文站：本地化标题优先，命中后不再尝试英文标题。
    assert_eq!(keywords(&zh.requests()), vec!["黑客帝国".to_owned()]);
    // 英文站：英文标题优先。
    assert_eq!(keywords(&en.requests()), vec!["The Matrix".to_owned()]);
    // 未声明语言：默认本地化优先，空结果后回退英文标题。
    assert_eq!(
        keywords(&fallback.requests()),
        vec!["黑客帝国".to_owned(), "The Matrix".to_owned()]
    );
}

fn keyword_rss_server(
    entries: Vec<(&'static str, FeedItem)>,
) -> impl Fn(&str, &str) -> MockReply + Send + Sync + 'static {
    move |path, query| {
        if path != "/feed.xml" {
            return if path == "/" {
                MockReply::html("<html><body>ok</body></html>".to_owned())
            } else {
                MockReply::status(404)
            };
        }
        let keyword = query_param(query, "q").unwrap_or_default();
        match entries.iter().find(|(key, _)| *key == keyword) {
            Some((_, item)) => MockReply::xml(feed_xml(std::slice::from_ref(item))),
            None => MockReply::xml(feed_xml(&[])),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_search_tv_season_five_uses_season_air_date() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![
            FeedItem::new("Breaking Bad S05 2012 1080p WEB-DL", 1, 30),
            FeedItem::new("Breaking Bad S05 2008 1080p WEB-DL", 2, 20),
            FeedItem::new("Breaking Bad S05E01 1080p WEB-DL", 3, 20),
        ],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "SeasonSite",
        "127.0.0.1",
        site.port(),
        1,
        None,
        10,
    )
    .await;

    let outcome = env
        .engine
        .search_media(media_query("1396", MediaType::Tv, Some(5)))
        .await
        .expect("media search");
    let titles: Vec<String> = outcome.results.iter().map(context_title).collect();
    assert!(titles.iter().any(|title| title.contains("2012")));
    assert!(titles.iter().any(|title| title.contains("S05E01")));
    assert!(
        !titles.iter().any(|title| title.contains("2008")),
        "season 5 aired 2012; first-air-year 2008 must not match: {titles:?}"
    );
    assert!(
        outcome
            .diagnostics
            .rejection_reasons
            .iter()
            .any(|reason| reason.code == "year_mismatch" && reason.count == 1),
        "{:?}",
        outcome.diagnostics.rejection_reasons
    );
    assert!(site.requests().iter().any(|uri| uri.contains("S05")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn site_scheduling_keeps_at_most_eight_in_flight() {
    let env = test_env().await;
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let reply_active = active.clone();
    let reply_max = max_active.clone();
    let server = MockServer::start(move |path, _query| {
        if path != "/feed.xml" {
            return MockReply::status(404);
        }
        let current = reply_active.fetch_add(1, Ordering::SeqCst) + 1;
        reply_max.fetch_max(current, Ordering::SeqCst);
        let done = reply_active.clone();
        MockReply::xml(feed_xml(&[FeedItem::new(
            "Concurrent Show 2024 1080p WEB-DL",
            1,
            10,
        )]))
        .delay(Duration::from_millis(120))
        .on_complete(move || {
            done.fetch_sub(1, Ordering::SeqCst);
        })
    })
    .await;
    for index in 0..12u32 {
        let name = format!("ConcurrentSite{index:02}");
        add_rss_site(
            &env.sites,
            &name,
            "127.0.0.1",
            server.port(),
            i64::from(index),
            None,
            10,
        )
        .await;
    }

    let started = Instant::now();
    let outcome = env
        .engine
        .search_title(title_query("Concurrent Show"))
        .await
        .expect("search completes");
    let elapsed = started.elapsed();
    assert_eq!(outcome.diagnostics.searched_sites.len(), 12);
    assert!(
        outcome
            .diagnostics
            .searched_sites
            .iter()
            .all(|site| site.outcome == "success")
    );
    let peak = max_active.load(Ordering::SeqCst);
    assert!(
        peak <= 8,
        "at most 8 site futures may run at once, saw {peak}"
    );
    assert!(peak >= 2, "sites should run concurrently, saw {peak}");
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert!(
        elapsed < Duration::from_millis(1100),
        "12 x 120ms should finish in ~2 batches, took {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn site_limit_caps_search_at_sixty_four_sites() {
    let env = test_env().await;
    let server = MockServer::start(rss_server(
        vec![FeedItem::new("Limit Show 2024 1080p WEB-DL", 1, 10)],
        Duration::ZERO,
    ))
    .await;
    let mut site_ids = Vec::new();
    for index in 0..70u32 {
        let name = format!("LimitSite{index:02}");
        let site = add_rss_site(
            &env.sites,
            &name,
            "127.0.0.1",
            server.port(),
            i64::from(index),
            None,
            10,
        )
        .await;
        site_ids.push(site.id);
    }

    let mut stream = env
        .engine
        .stream_title(title_query("Limit Show"))
        .expect("stream builds");
    let mut start_total = None;
    let mut site_events = 0usize;
    let mut done = None;
    while let Some(event) = stream.next_event().await {
        match event {
            SearchStreamEvent::Start { total_sites, .. } => start_total = Some(total_sites),
            SearchStreamEvent::Site { .. } => site_events += 1,
            SearchStreamEvent::Done { diagnostics, .. } => done = Some(diagnostics),
            _ => {}
        }
    }
    assert_eq!(start_total, Some(64));
    assert_eq!(site_events, 64);
    let diagnostics = done.expect("done event");
    assert_eq!(diagnostics.searched_sites.len(), 64);
    assert!(
        diagnostics
            .warnings
            .iter()
            .any(|warning| warning.code == "site_limit_reached")
    );
    assert_eq!(server.requests().len(), 64);

    let mut explicit = title_query("Limit Show");
    explicit.site_ids = Some(site_ids);
    let mut stream = env
        .engine
        .stream_title(explicit)
        .expect("explicit stream builds");
    let mut start_total = None;
    let mut site_events = 0usize;
    let mut done = None;
    while let Some(event) = stream.next_event().await {
        match event {
            SearchStreamEvent::Start { total_sites, .. } => start_total = Some(total_sites),
            SearchStreamEvent::Site { .. } => site_events += 1,
            SearchStreamEvent::Done { diagnostics, .. } => done = Some(diagnostics),
            _ => {}
        }
    }
    assert_eq!(start_total, Some(64));
    assert_eq!(site_events, 64);
    let diagnostics = done.expect("done event");
    assert_eq!(diagnostics.searched_sites.len(), 64);
    assert!(
        diagnostics
            .warnings
            .iter()
            .any(|warning| warning.code == "site_limit_reached")
    );
    assert_eq!(server.requests().len(), 128);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_error_codes_are_safe() {
    let env = test_env().await;
    let server = MockServer::start(|path, _query| {
        if path == "/feed.xml" {
            MockReply {
                status: 500,
                body: "super-secret upstream body".to_owned(),
                content_type: "text/plain",
                delay: Duration::ZERO,
                after: None,
            }
        } else {
            MockReply::status(404)
        }
    })
    .await;
    add_rss_site(
        &env.sites,
        "ErrorSite",
        "127.0.0.1",
        server.port(),
        1,
        None,
        10,
    )
    .await;

    let mut stream = env
        .engine
        .stream_title(title_query("anything"))
        .expect("stream builds");
    let mut page_error = None;
    let mut done = None;
    while let Some(event) = stream.next_event().await {
        match event {
            SearchStreamEvent::Site { page, .. } => page_error = page.error.clone(),
            SearchStreamEvent::Done { diagnostics, .. } => done = Some(diagnostics),
            _ => {}
        }
    }
    assert_eq!(page_error.as_deref(), Some("http_500"));
    let diagnostics = done.expect("done event");
    let warning = diagnostics
        .warnings
        .iter()
        .find(|warning| warning.code == "provider_error")
        .expect("provider warning");
    assert_eq!(warning.message.as_deref(), Some("http_500"));
    let serialized = serde_json::to_string(&diagnostics).expect("diagnostics serialize");
    assert!(!serialized.contains("super-secret"));
    assert!(!serialized.contains("upstream body"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reidentify_explicit_detail_ignores_title_derived_type_hint() {
    let tmdb = MockServer::start(tmdb_server()).await;
    let env = test_env_with(tmdb_config(format!("http://127.0.0.1:{}", tmdb.port()))).await;
    let site = MockServer::start(rss_server(
        vec![FeedItem::new("Fight Club S01E01 1999 1080p", 1, 10)],
        Duration::ZERO,
    ))
    .await;
    add_rss_site(
        &env.sites,
        "TvHintSite",
        "127.0.0.1",
        site.port(),
        1,
        None,
        10,
    )
    .await;

    env.engine
        .search_title(title_query("Fight Club"))
        .await
        .expect("search completes");
    let listed = env.engine.torrent_cache().list(None, None, false);
    assert_eq!(listed.count, 1);
    let item = &listed.data[0];
    let data = env
        .engine
        .reidentify_torrent(
            &item.domain,
            &item.hash,
            Some(("tmdb".to_owned(), "550".to_owned())),
        )
        .await
        .expect("reidentify ok")
        .expect("entry exists");
    assert_eq!(data.media_source.as_deref(), Some("tmdb"));
    assert_eq!(data.media_id.as_deref(), Some("550"));
    assert_eq!(data.media_name.as_deref(), Some("Fight Club"));
    let requests = tmdb.requests();
    assert!(
        requests.iter().any(|uri| uri.starts_with("/movie/550")),
        "explicit detail must resolve movie without a TV type hint: {requests:?}"
    );
    assert!(
        !requests.iter().any(|uri| uri.starts_with("/tv/550")),
        "title-derived TV hint must not be passed: {requests:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_error_summary_never_leaks_upstream_403_body_or_query_secrets() {
    let secret_passkey = "SECRET_PASSKEY_403";
    let secret_cookie = "SECRET_COOKIE_403";
    let secret_apikey = "SECRET_APIKEY_403";
    let body = format!(
        "{}passkey={secret_passkey} cookie={secret_cookie} apikey={secret_apikey}",
        "x".repeat(240)
    );
    let server = MockServer::start(move |path, _query| {
        if path == "/feed.xml" {
            MockReply {
                status: 403,
                body: body.clone(),
                content_type: "text/plain",
                delay: Duration::ZERO,
                after: None,
            }
        } else {
            MockReply::status(404)
        }
    })
    .await;
    let env = test_env().await;
    let url = format!("http://127.0.0.1:{}", server.port());
    env.sites
        .create(&NewSite {
            name: "ForbiddenSite".to_owned(),
            domain: site_domain("ForbiddenSite"),
            url: url.clone(),
            priority: 1,
            rss: Some(format!("{url}/feed.xml?passkey={secret_passkey}")),
            cookie: Some(secret_cookie.to_owned()),
            ua: None,
            apikey: Some(secret_apikey.to_owned()),
            token: None,
            filter: None,
            note: None,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 10,
            is_active: true,
        })
        .await
        .expect("site is created");
    let mut stream = env
        .engine
        .stream_title(title_query("Show"))
        .expect("stream builds");
    let mut serialized = String::new();
    let mut saw_http_403 = false;
    while let Some(event) = stream.next_event().await {
        if let SearchStreamEvent::Site { page, .. } = &event {
            if page.error.as_deref() == Some("http_403") {
                saw_http_403 = true;
            }
        }
        serialized.push_str(&serde_json::to_string(&event).expect("event serializes"));
    }
    assert!(saw_http_403, "403 should be summarized as http_403");
    for secret in [
        secret_passkey,
        secret_cookie,
        secret_apikey,
        "passkey=",
        "cookie=",
    ] {
        assert!(
            !serialized.contains(secret),
            "SSE/event output leaked upstream body marker {secret}"
        );
    }
    assert!(!serialized.contains("xxxxxxxx"));
}
