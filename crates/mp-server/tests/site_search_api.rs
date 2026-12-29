//! Phase 3 站点 / 搜索 / 种子缓存 API 端到端集成测试。
//!
//! 使用真实 TCP、`init_state` 与本地 Mock 站点/TMDB/CookieCloud 服务覆盖：
//! 站点 CRUD 与严格校验、普通用户最小投影、凭据保留、优先级、Cookie 设置、
//! CookieCloud 同步、站点统计、连通性测试、资源浏览、一次性搜索与最近上下文、
//! SSE 鉴权/增量事件/慢站隔离/断开取消/并发上限 429，以及种子缓存 CRUD 与重识别。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use mp_clients::{derive_cookiecloud_key, encrypt_cookiecloud};
use mp_core::AppConfig;
use mp_server::{AppState, build_app, init_state};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const ADMIN_PASSWORD: &str = "AdminPass123!";
const ADMIN_API_KEY: &str = "admin-api-key-0123456789";
const ALICE_PASSWORD: &str = "AlicePass123!";
const CC_KEY: &str = "9c1d7c7b-1a2b-4c3d-8e9f-0a1b2c3d4e5f";
const CC_PASSWORD: &str = "cookiecloud-pass-123";
const CC_COOKIE: &str = "session=cc-synced-cookie";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn temp_dir(label: &str) -> TempDir {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "omnipilot-site-search-{}-{label}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("test temp dir is created");
    TempDir { path }
}

struct MockServer {
    addr: SocketAddr,
    handle: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_mock(router: Router) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock listener binds");
    let addr = listener.local_addr().expect("mock addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    MockServer { addr, handle }
}

/// Mock 站点运行期计数：搜索命中、慢请求命中与在途慢请求数。
#[derive(Clone, Default)]
struct SiteMock {
    search_hits: Arc<AtomicUsize>,
    slow_hits: Arc<AtomicUsize>,
    slow_active: Arc<AtomicUsize>,
}

/// 在途慢请求守卫：请求 future 被丢弃（客户端断开）时自动递减。
struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn mock_site_router(mock: SiteMock) -> Router {
    Router::new()
        .route("/", get(mock_site_home))
        .route("/api/torrents", get(mock_site_torrents))
        .route("/api/slow", get(mock_site_slow))
        .with_state(mock)
}

async fn mock_site_home() -> &'static str {
    "<html><body>mock tracker home</body></html>"
}

fn torrent_item(title: &str, id: u64) -> Value {
    json!({
        "attributes": {
            "name": title,
            "description": "Mock release description",
            "download_link": format!("/dl/{id}.torrent"),
            "details_link": format!("/details/{id}"),
            "size": 2_147_483_648u64,
            "seeders": 42,
            "leechers": 3,
            "completed": 7,
            "created_at": "2024-05-01 12:00:00",
        }
    })
}

async fn mock_site_torrents(State(mock): State<SiteMock>) -> Json<Value> {
    mock.search_hits.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "data": [
            torrent_item("Fight Club 1999 1080p BluRay x264", 1),
            torrent_item("Fight Club 1999 2160p WEB-DL HDR", 2),
        ]
    }))
}

async fn mock_site_slow(State(mock): State<SiteMock>) -> Json<Value> {
    mock.slow_hits.fetch_add(1, Ordering::SeqCst);
    mock.slow_active.fetch_add(1, Ordering::SeqCst);
    let _guard = ActiveGuard(Arc::clone(&mock.slow_active));
    tokio::time::sleep(Duration::from_secs(60)).await;
    Json(json!({"data": []}))
}

fn tmdb_router() -> Router {
    Router::new()
        .route("/movie/{id}", get(mock_tmdb_movie))
        .route("/tv/{id}", get(mock_tmdb_tv))
}

async fn mock_tmdb_movie(AxumPath(id): AxumPath<String>) -> Response {
    if id == "999999" {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"status_message": "not found"})),
        )
            .into_response();
    }
    let numeric = id.parse::<u64>().unwrap_or(550);
    Json(json!({
        "id": numeric,
        "title": "Fight Club",
        "original_title": "Fight Club",
        "release_date": "1999-10-15",
        "overview": "Insomnia and soap.",
        "poster_path": "/poster.jpg",
        "backdrop_path": "/backdrop.jpg",
        "vote_average": 8.4,
        "genre_ids": [18, 53],
        "imdb_id": "tt0137523",
        "runtime": 139,
        "status": "Released",
        "tagline": "Mischief. Mayhem. Soap.",
        "genres": [{"id": 18, "name": "Drama"}],
    }))
    .into_response()
}

async fn mock_tmdb_tv(AxumPath(id): AxumPath<String>) -> Json<Value> {
    let numeric = id.parse::<u64>().unwrap_or(1396);
    Json(json!({
        "id": numeric,
        "name": "Breaking Bad",
        "title": "Breaking Bad",
        "original_name": "Breaking Bad",
        "original_title": "Breaking Bad",
        "first_air_date": "2008-01-20",
        "release_date": "2008-01-20",
        "overview": "A chemistry teacher turns to crime.",
        "poster_path": "/bb-poster.jpg",
        "backdrop_path": "/bb-backdrop.jpg",
        "vote_average": 9.3,
        "genre_ids": [18, 80],
        "number_of_seasons": 5,
        "number_of_episodes": 62,
        "status": "Ended",
        "genres": [{"id": 18, "name": "Drama"}],
    }))
}

fn cookiecloud_router() -> Router {
    Router::new().route("/get/{key}", get(mock_cookiecloud))
}

async fn mock_cookiecloud(AxumPath(_key): AxumPath<String>) -> Json<Value> {
    let passphrase = derive_cookiecloud_key(CC_KEY, CC_PASSWORD);
    let plaintext = json!({
        "cookie_data": {
            "mock.example": [
                {"name": "session", "value": "cc-synced-cookie", "domain": ".mock.example"}
            ]
        }
    });
    let bytes = serde_json::to_vec(&plaintext).expect("cookiecloud payload encodes");
    let encrypted = encrypt_cookiecloud(&bytes, passphrase.as_bytes(), *b"12345678");
    Json(json!({"encrypted": encrypted}))
}

#[derive(Clone)]
struct Session {
    token: String,
    cookie: String,
}

struct TestServer {
    base: String,
    state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
    _dir: TempDir,
    _site: MockServer,
    _tmdb: MockServer,
    _cookiecloud: MockServer,
    site_addr: SocketAddr,
    tmdb_addr: SocketAddr,
    cookiecloud_addr: SocketAddr,
    mock: SiteMock,
    client: reqwest::Client,
}

impl TestServer {
    async fn start() -> Self {
        let mock = SiteMock::default();
        let site = spawn_mock(mock_site_router(mock.clone())).await;
        let tmdb = spawn_mock(tmdb_router()).await;
        let cookiecloud = spawn_mock(cookiecloud_router()).await;
        let dir = temp_dir("server");
        let mut config = AppConfig {
            data_dir: dir.path().to_path_buf(),
            host: "127.0.0.1".to_owned(),
            port: 0,
            ..AppConfig::default()
        };
        config.api_prefix = "/api/v1".to_owned();
        let state = init_state(config).await.expect("state initializes");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener binds");
        let addr = listener.local_addr().expect("local addr");
        let app = build_app(state.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            base: format!("http://{addr}"),
            state,
            shutdown: Some(shutdown_tx),
            handle,
            _dir: dir,
            site_addr: site.addr,
            tmdb_addr: tmdb.addr,
            cookiecloud_addr: cookiecloud.addr,
            _site: site,
            _tmdb: tmdb,
            _cookiecloud: cookiecloud,
            mock,
            client: reqwest::Client::new(),
        }
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.handle.await;
        self.state.db.close().await;
    }

    async fn login(&self, username: &str, password: &str) -> Session {
        let response = self
            .client
            .post(format!("{}/api/v1/login/access-token", self.base))
            .form(&[("username", username), ("password", password)])
            .send()
            .await
            .expect("login request");
        assert_eq!(response.status().as_u16(), 200, "login failed");
        let cookie = response
            .headers()
            .get("set-cookie")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or(value).to_owned())
            .expect("resource cookie header");
        let value: Value = response.json().await.expect("login JSON");
        Session {
            token: value["access_token"]
                .as_str()
                .expect("access token")
                .to_owned(),
            cookie,
        }
    }

    async fn init_admin(&self) -> Session {
        let response = self
            .client
            .post(format!("{}/api/v1/login/initialization", self.base))
            .json(&json!({
                "username": "admin",
                "password": ADMIN_PASSWORD,
                "confirm_password": ADMIN_PASSWORD,
                "api_key": ADMIN_API_KEY
            }))
            .send()
            .await
            .expect("init request");
        assert_eq!(response.status().as_u16(), 200, "initialization failed");
        self.login("admin", ADMIN_PASSWORD).await
    }

    async fn create_user(&self, admin: &Session, name: &str, password: &str) -> Session {
        let response = self
            .client
            .post(format!("{}/api/v1/user/", self.base))
            .bearer_auth(&admin.token)
            .json(&json!({
                "name": name,
                "password": password,
                "is_superuser": false,
                "is_active": true
            }))
            .send()
            .await
            .expect("create user");
        assert_eq!(response.status().as_u16(), 200, "create user failed");
        self.login(name, password).await
    }

    async fn set_setting(&self, admin: &Session, key: &str, value: Value) {
        let (status, _, body) = self
            .post(admin, &format!("/api/v1/system/setting/{key}"), value)
            .await;
        assert_eq!(status, 200, "setting {key} failed: {body}");
    }

    async fn get(&self, auth: &Session, path: &str) -> (u16, HeaderMap, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .bearer_auth(&auth.token)
            .send()
            .await
            .expect("GET request");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let value: Value = response.json().await.expect("JSON response");
        (status, headers, value)
    }

    async fn get_anon(&self, path: &str) -> (u16, HeaderMap, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("anonymous GET request");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let value: Value = response.json().await.expect("JSON response");
        (status, headers, value)
    }

    async fn post(&self, auth: &Session, path: &str, body: Value) -> (u16, HeaderMap, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.base))
            .bearer_auth(&auth.token)
            .json(&body)
            .send()
            .await
            .expect("POST request");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let value: Value = response.json().await.expect("JSON response");
        (status, headers, value)
    }

    async fn put(&self, auth: &Session, path: &str, body: Value) -> (u16, HeaderMap, Value) {
        let response = self
            .client
            .put(format!("{}{path}", self.base))
            .bearer_auth(&auth.token)
            .json(&body)
            .send()
            .await
            .expect("PUT request");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let value: Value = response.json().await.expect("JSON response");
        (status, headers, value)
    }

    async fn delete(&self, auth: &Session, path: &str) -> (u16, HeaderMap, Value) {
        let response = self
            .client
            .delete(format!("{}{path}", self.base))
            .bearer_auth(&auth.token)
            .send()
            .await
            .expect("DELETE request");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let value: Value = response.json().await.expect("JSON response");
        (status, headers, value)
    }

    fn site_body(&self, name: &str, domain: &str, active: bool) -> Value {
        json!({
            "name": name,
            "domain": domain,
            "url": format!("http://{}/", self.site_addr),
            "pri": 10,
            "timeout": 5,
            "is_active": active,
            "note": {"schema": "json", "search_path": "/api/torrents?search={keyword}&page={page}"},
        })
    }

    async fn create_site(&self, admin: &Session, domain: &str, body: Value) -> i64 {
        let (status, _, value) = self.post(admin, "/api/v1/site/", body).await;
        assert_eq!(status, 200, "create site failed: {value}");
        self.state
            .sites
            .get_by_domain(domain)
            .await
            .expect("site lookup")
            .expect("site exists")
            .id
    }

    async fn configure_tmdb(&self, admin: &Session) {
        self.set_setting(admin, "TMDB_API_KEY", json!("test-key"))
            .await;
        self.set_setting(
            admin,
            "TMDB_API_DOMAIN",
            json!(format!("http://{}", self.tmdb_addr)),
        )
        .await;
        self.set_setting(admin, "DOUBAN_ENABLED", json!(false))
            .await;
    }

    async fn sse(&self, cookie: &str, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{path}", self.base))
            .header("cookie", cookie)
            .send()
            .await
            .expect("SSE request")
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn assert_validation(body: &Value, location: &[&str]) {
    assert_eq!(body["success"], json!(false), "body: {body}");
    assert_eq!(body["message"], json!("请求参数不正确"), "body: {body}");
    let issues = body["data"].as_array().expect("validation issue array");
    assert!(!issues.is_empty(), "body: {body}");
    let actual: Vec<&str> = issues[0]["location"]
        .as_array()
        .expect("location array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(actual, location, "body: {body}");
    assert!(issues[0]["message"].is_string());
    assert_eq!(issues[0]["error_type"], json!("value_error"));
}

fn title_of(item: &Value) -> &str {
    item["torrent_info"]["title"]
        .as_str()
        .expect("torrent title")
}

/// 简易 SSE 解析器：按空行分块，忽略注释（keep-alive），读取默认 `data:` 帧
/// 并取 JSON 的 `type` 字段作为事件名；同时记录是否出现命名 `event:` 帧。
struct SseStream {
    response: reqwest::Response,
    buffer: String,
    ready: Vec<(String, Value)>,
    ended: bool,
    saw_named_event: bool,
}

impl SseStream {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            buffer: String::new(),
            ready: Vec::new(),
            ended: false,
            saw_named_event: false,
        }
    }

    fn drain_blocks(&mut self) {
        while let Some(index) = self.buffer.find("\n\n") {
            let block = self.buffer[..index].to_owned();
            self.buffer.drain(..index + 2);
            let mut data = String::new();
            for line in block.lines() {
                let line = line.trim_end_matches('\r');
                if line.starts_with("event:") {
                    self.saw_named_event = true;
                } else if let Some(rest) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(rest.trim_start());
                }
            }
            if data.is_empty() {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(&data) {
                let event_name = value["type"].as_str().unwrap_or("message").to_owned();
                self.ready.push((event_name, value));
            }
        }
    }

    async fn next(&mut self, timeout: Duration) -> Option<(String, Value)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.drain_blocks();
            if !self.ready.is_empty() {
                return Some(self.ready.remove(0));
            }
            if self.ended {
                return None;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, self.response.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    self.buffer
                        .push_str(&String::from_utf8_lossy(bytes.as_ref()));
                }
                Ok(Ok(None)) => {
                    self.ended = true;
                }
                _ => return None,
            }
        }
    }

    async fn collect_until_done(&mut self, timeout: Duration) -> Vec<(String, Value)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Some(event) = self.next(remaining).await else {
                break;
            };
            let done = event.0 == "done";
            events.push(event);
            if done {
                break;
            }
        }
        events
    }
}

fn sse_names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

#[tokio::test]
async fn site_crud_projection_and_validation() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    // 未认证访问被拒绝。
    let (status, _, _) = server.get_anon("/api/v1/site/").await;
    assert_eq!(status, 401);

    // 空列表与分页头。
    let (status, headers, body) = server.get(&alice, "/api/v1/site/").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"], json!([]));
    assert_eq!(header(&headers, "x-total-count"), Some("0"));

    // 创建站点：严格校验 -> 422 ValidationIssue[]。
    let invalid_cases: Vec<(Value, Vec<&str>)> = vec![
        (
            json!({"domain": "mock.example", "url": "http://mock.example/"}),
            vec!["body", "name"],
        ),
        (
            json!({"name": " ", "domain": "mock.example", "url": "http://mock.example/"}),
            vec!["body", "name"],
        ),
        (
            json!({"name": "X", "domain": "bad host!", "url": "http://mock.example/"}),
            vec!["body", "domain"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "ftp://mock.example/"}),
            vec!["body", "url"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://user:pass@mock.example/"}),
            vec!["body", "url"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "timeout": 2}),
            vec!["body", "timeout"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "timeout": 61}),
            vec!["body", "timeout"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "pri": -1}),
            vec!["body", "pri"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "pri": 10001}),
            vec!["body", "pri"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "limit_interval": 0}),
            vec!["body", "limit_interval"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "limit_count": 1001}),
            vec!["body", "limit_count"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "limit_seconds": 3601}),
            vec!["body", "limit_seconds"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "note": "not-object"}),
            vec!["body", "note"],
        ),
        (
            json!({"name": "X", "domain": "mock.example", "url": "http://mock.example/", "cookie": "a=b\nc=d"}),
            vec!["body", "cookie"],
        ),
    ];
    for (payload, location) in invalid_cases {
        let (status, _, body) = server.post(&admin, "/api/v1/site/", payload).await;
        assert_eq!(status, 422, "payload expected 422: {body}");
        assert_validation(&body, &location);
    }
    // 普通用户不能创建站点。
    let (status, _, _) = server
        .post(
            &alice,
            "/api/v1/site/",
            server.site_body("Alice Site", "alice.example", true),
        )
        .await;
    assert_eq!(status, 403);

    // 合法创建：域名归一化（scheme/大小写/路径/查询），凭据落库。
    let mut body_a = server.site_body("Mock Site", "https://MOCK.example/path?x=1", true);
    body_a["rss"] = json!("http://mock.example/rss.xml?passkey=secret-rss");
    body_a["cookie"] = json!("uid=1; pass=secret-cookie");
    body_a["ua"] = json!("TestUA/1.0");
    body_a["apikey"] = json!("secret-api-key");
    body_a["token"] = json!("secret-token");
    body_a["filter"] = json!("1080p");
    body_a["proxy"] = json!(true);
    body_a["limit_interval"] = json!(60);
    body_a["limit_count"] = json!(50);
    body_a["limit_seconds"] = json!(1);
    body_a["downloader"] = json!("qb");
    let (status, _, body) = server.post(&admin, "/api/v1/site/", body_a).await;
    assert_eq!(status, 200, "create site: {body}");
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["data"], Value::Null);

    let site_a = server
        .state
        .sites
        .get_by_domain("mock.example")
        .await
        .expect("lookup")
        .expect("site created");
    assert_eq!(site_a.domain, "mock.example");
    assert_eq!(site_a.pri, 10);
    assert_eq!(site_a.timeout, 5);
    assert_eq!(site_a.cookie.as_deref(), Some("uid=1; pass=secret-cookie"));
    assert_eq!(site_a.apikey.as_deref(), Some("secret-api-key"));
    assert_eq!(site_a.token.as_deref(), Some("secret-token"));

    // 重复域名：创建返回 409 conflict。
    let (status, _, body) = server
        .post(
            &admin,
            "/api/v1/site/",
            server.site_body("Duplicate", "mock.example", true),
        )
        .await;
    assert_eq!(status, 409, "duplicate domain: {body}");
    assert_eq!(body["success"], json!(false));

    let site_b = server
        .create_site(
            &admin,
            "inactive.example",
            server.site_body("Inactive Site", "inactive.example", false),
        )
        .await;
    let mut body_c = server.site_body("Active RSS Site", "rss.example", true);
    body_c["rss"] = json!("http://rss.example/feed.xml");
    let site_c = server.create_site(&admin, "rss.example", body_c).await;

    // 更新为已存在域名同样 409。
    let (status, _, body) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_b, "domain": "mock.example"}),
        )
        .await;
    assert_eq!(status, 409, "duplicate domain on update: {body}");

    // 超管全量列表：脱敏投影 + 分页头。
    let (status, headers, body) = server.get(&admin, "/api/v1/site/").await;
    assert_eq!(status, 200);
    let data = body["data"].as_array().expect("site array");
    assert_eq!(data.len(), 3);
    assert_eq!(header(&headers, "x-total-count"), Some("3"));
    assert_eq!(header(&headers, "x-result-count"), Some("3"));
    assert_eq!(header(&headers, "x-page"), Some("1"));
    // page/count 均省略 -> 不切片，page_size 为完整长度。
    assert_eq!(header(&headers, "x-page-size"), Some("3"));
    let full = data
        .iter()
        .find(|item| item["id"] == json!(site_a.id))
        .expect("site a in list");
    assert_eq!(full["name"], json!("Mock Site"));
    assert_eq!(full["domain"], json!("mock.example"));
    assert_eq!(full["cookie"], json!("[REDACTED]"));
    assert_eq!(full["apikey"], json!("[REDACTED]"));
    assert_eq!(full["token"], json!("[REDACTED]"));
    assert_eq!(full["rss"], json!("[REDACTED]"));
    assert_eq!(full["ua"], json!("TestUA/1.0"));
    assert_eq!(full["proxy"], json!(true));
    assert_eq!(full["note"]["schema"], json!("json"));
    let rendered = body.to_string();
    assert!(!rendered.contains("secret-cookie"));
    assert!(!rendered.contains("secret-api-key"));
    assert!(!rendered.contains("secret-token"));
    assert!(!rendered.contains("secret-rss"));

    // 普通用户列表：仅启用站点 + SiteOption 最小投影。
    let (status, headers, body) = server.get(&alice, "/api/v1/site/").await;
    assert_eq!(status, 200);
    let options = body["data"].as_array().expect("option array");
    assert_eq!(options.len(), 2);
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    for option in options {
        let keys: Vec<&str> = option
            .as_object()
            .expect("option object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 3, "option keys: {keys:?}");
        assert!(option.get("id").is_some());
        assert!(option.get("name").is_some());
        assert!(option.get("is_active").is_some());
        assert_eq!(option["is_active"], json!(true));
        assert!(option.get("url").is_none());
        assert!(option.get("cookie").is_none());
    }
    assert!(!body.to_string().contains("mock.example"));

    // 分页切片。
    let (status, headers, body) = server.get(&alice, "/api/v1/site/?page=2&count=1").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"].as_array().expect("array").len(), 1);
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-page"), Some("2"));
    assert_eq!(header(&headers, "x-page-size"), Some("1"));
    let (status, _, body) = server.get(&alice, "/api/v1/site/?count=201").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "count"]);
    let (status, _, body) = server.get(&alice, "/api/v1/site/?page=0").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "page"]);
    let (status, _, _) = server.get(&alice, "/api/v1/site/?page=abc").await;
    assert_eq!(status, 422);

    // 详情：仅超管；返回脱敏记录。
    let (status, _, body) = server
        .get(&admin, &format!("/api/v1/site/{}", site_a.id))
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["id"], json!(site_a.id));
    assert_eq!(body["data"]["cookie"], json!("[REDACTED]"));
    let (status, _, _) = server
        .get(&alice, &format!("/api/v1/site/{}", site_a.id))
        .await;
    assert_eq!(status, 403);
    let (status, _, _) = server.get(&admin, "/api/v1/site/999999").await;
    assert_eq!(status, 404);
    let (status, _, _) = server.get(&admin, "/api/v1/site/not-a-number").await;
    assert_eq!(status, 422);

    // 按域名查询：仅超管；归一化 + 脱敏。
    let (status, _, _) = server
        .get(&alice, "/api/v1/site/domain/MOCK.example.")
        .await;
    assert_eq!(status, 403);
    let (status, _, body) = server
        .get(&admin, "/api/v1/site/domain/MOCK.example.")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["domain"], json!("mock.example"));
    assert_eq!(body["data"]["cookie"], json!("[REDACTED]"));
    let (status, _, _) = server
        .get(&admin, "/api/v1/site/domain/missing.example")
        .await;
    assert_eq!(status, 404);

    // RSS 列表：超管全量（仅含 rss 的站点），普通用户仅启用站点选项。
    let (status, _, body) = server.get(&admin, "/api/v1/site/rss").await;
    assert_eq!(status, 200);
    let rss = body["data"].as_array().expect("rss array");
    assert_eq!(rss.len(), 2);
    assert!(rss.iter().all(|site| site["rss"] == json!("[REDACTED]")));
    let (status, _, body) = server.get(&alice, "/api/v1/site/rss").await;
    assert_eq!(status, 200);
    let rss = body["data"].as_array().expect("rss array");
    assert_eq!(rss.len(), 2);
    assert!(rss.iter().any(|site| site["id"] == json!(site_c)));
    assert!(rss.iter().all(|site| site.get("rss").is_none()));
    assert!(rss.iter().all(|site| site.get("url").is_none()));

    // 更新：缺失/[REDACTED] 凭据保留原值；显式 null 清空可选字段；其余字段保留。
    let (status, _, body) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({
                "id": site_a.id,
                "name": "Mock Site Renamed",
                "apikey": "[REDACTED]",
                "ua": null,
                "filter": "720p",
                "timeout": 10,
                "pri": 3
            }),
        )
        .await;
    assert_eq!(status, 200, "update site: {body}");
    let updated = server
        .state
        .sites
        .get_by_id(site_a.id)
        .await
        .expect("lookup")
        .expect("site exists");
    assert_eq!(updated.name, "Mock Site Renamed");
    assert_eq!(updated.cookie.as_deref(), Some("uid=1; pass=secret-cookie"));
    assert_eq!(updated.apikey.as_deref(), Some("secret-api-key"));
    assert_eq!(updated.token.as_deref(), Some("secret-token"));
    assert_eq!(
        updated.rss.as_deref(),
        Some("http://mock.example/rss.xml?passkey=secret-rss")
    );
    assert_eq!(updated.ua, None);
    assert_eq!(updated.filter.as_deref(), Some("720p"));
    assert_eq!(updated.timeout, 10);
    assert_eq!(updated.pri, 3);
    assert!(updated.proxy);

    // 超管可显式清空凭据（null 或空串）。
    let (status, _, body) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_a.id, "cookie": "", "token": null, "rss": ""}),
        )
        .await;
    assert_eq!(status, 200, "clear credentials: {body}");
    let updated = server
        .state
        .sites
        .get_by_id(site_a.id)
        .await
        .expect("lookup")
        .expect("site exists");
    assert_eq!(updated.cookie, None);
    assert_eq!(updated.token, None);
    assert_eq!(updated.rss, None);
    assert_eq!(updated.apikey.as_deref(), Some("secret-api-key"));

    // 显式非空凭据可覆盖。
    let (status, _, _) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_a.id, "cookie": "new=1", "ua": "UA2"}),
        )
        .await;
    assert_eq!(status, 200);
    let updated = server
        .state
        .sites
        .get_by_id(site_a.id)
        .await
        .expect("lookup")
        .expect("site exists");
    assert_eq!(updated.cookie.as_deref(), Some("new=1"));
    assert_eq!(updated.ua.as_deref(), Some("UA2"));

    // 非超管 PUT 一律 403 Forbidden（权限收紧为 Superuser），不得修改任何字段。
    let before = server
        .state
        .sites
        .get_by_id(site_a.id)
        .await
        .expect("lookup")
        .expect("site exists");
    for payload in [
        json!({"id": site_a.id, "cookie": null}),
        json!({"id": site_a.id, "cookie": ""}),
        json!({"id": site_a.id, "cookie": "[REDACTED]"}),
        json!({"id": site_a.id, "cookie": "alice=evil", "name": "Alice Renamed"}),
        json!({"id": site_a.id, "domain": "other.example"}),
        json!({"id": site_a.id, "url": format!("http://{}/elsewhere", server.site_addr)}),
        json!({"id": site_a.id, "domain": "mock.example", "url": format!("http://{}/", server.site_addr)}),
    ] {
        let (status, _, body) = server.put(&alice, "/api/v1/site/", payload).await;
        assert_eq!(status, 403, "non-superuser PUT must be forbidden: {body}");
        assert_eq!(body["success"], json!(false));
    }
    let after = server
        .state
        .sites
        .get_by_id(site_a.id)
        .await
        .expect("lookup")
        .expect("site exists");
    assert_eq!(after.name, before.name);
    assert_eq!(after.domain, before.domain);
    assert_eq!(after.url, before.url);
    assert_eq!(after.cookie, before.cookie);
    assert_eq!(after.apikey, before.apikey);
    assert_eq!(after.token, before.token);
    assert_eq!(after.rss, before.rss);
    // 超管可修改 domain。
    let (status, _, body) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_a.id, "domain": "renamed.example"}),
        )
        .await;
    assert_eq!(status, 200, "admin change domain: {body}");
    let updated = server
        .state
        .sites
        .get_by_id(site_a.id)
        .await
        .expect("lookup")
        .expect("site exists");
    assert_eq!(updated.domain, "renamed.example");
    // 改回原域名供后续断言使用。
    let (status, _, _) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_a.id, "domain": "mock.example"}),
        )
        .await;
    assert_eq!(status, 200);

    // 更新校验与 404。
    let (status, _, body) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_a.id, "timeout": 1}),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["body", "timeout"]);
    let (status, _, body) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": site_a.id, "url": "javascript:alert(1)"}),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["body", "url"]);
    let (status, _, _) = server
        .put(
            &admin,
            "/api/v1/site/",
            json!({"id": 999999, "name": "Ghost"}),
        )
        .await;
    assert_eq!(status, 404);
    let (status, _, _) = server
        .put(
            &alice,
            "/api/v1/site/",
            json!({"id": 999999, "name": "Ghost"}),
        )
        .await;
    assert_eq!(status, 403);

    // 删除：超管；删除后 404；普通用户 403。
    let (status, _, _) = server
        .delete(&alice, &format!("/api/v1/site/{}", site_b))
        .await;
    assert_eq!(status, 403);
    let (status, _, body) = server
        .delete(&admin, &format!("/api/v1/site/{}", site_a.id))
        .await;
    assert_eq!(status, 200, "delete site: {body}");
    let (status, _, _) = server
        .get(&admin, &format!("/api/v1/site/{}", site_a.id))
        .await;
    assert_eq!(status, 404);
    let (status, _, _) = server
        .delete(&admin, &format!("/api/v1/site/{}", site_a.id))
        .await;
    assert_eq!(status, 404);

    server.stop().await;
}

#[tokio::test]
async fn site_priorities_cookie_set_test_statistics_and_browse() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    let site_a = server
        .create_site(
            &admin,
            "mock.example",
            server.site_body("Mock Site", "mock.example", true),
        )
        .await;
    let site_b = server
        .create_site(
            &admin,
            "other.example",
            server.site_body("Other Site", "other.example", true),
        )
        .await;

    // 批量优先级（事务）。
    let (status, _, body) = server
        .post(
            &admin,
            "/api/v1/site/priorities",
            json!([{"id": site_a, "pri": 9}, {"id": site_b, "pri": 2}]),
        )
        .await;
    assert_eq!(status, 200, "priorities: {body}");
    assert_eq!(
        server
            .state
            .sites
            .get_by_id(site_a)
            .await
            .expect("lookup")
            .expect("site")
            .pri,
        9
    );
    assert_eq!(
        server
            .state
            .sites
            .get_by_id(site_b)
            .await
            .expect("lookup")
            .expect("site")
            .pri,
        2
    );
    let (status, _, body) = server
        .post(
            &admin,
            "/api/v1/site/priorities",
            json!([{"id": site_a, "pri": 10001}]),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["body", "pri"]);
    let too_many: Vec<Value> = (0..1001)
        .map(|index| json!({"id": index + 1, "pri": 1}))
        .collect();
    let (status, _, _) = server
        .post(&admin, "/api/v1/site/priorities", Value::Array(too_many))
        .await;
    assert_eq!(status, 422);
    let (status, _, _) = server
        .post(
            &alice,
            "/api/v1/site/priorities",
            json!([{"id": site_a, "pri": 1}]),
        )
        .await;
    assert_eq!(status, 403);

    // Cookie 设置：合法保存，非法 422，缺失站点 404，普通用户 403。
    let (status, _, body) = server
        .post(
            &admin,
            &format!("/api/v1/site/cookie/{site_a}/set"),
            json!({"cookie": "a=b; c=d", "ua": "UA2"}),
        )
        .await;
    assert_eq!(status, 200, "cookie set: {body}");
    let saved = server
        .state
        .sites
        .get_by_id(site_a)
        .await
        .expect("lookup")
        .expect("site");
    assert_eq!(saved.cookie.as_deref(), Some("a=b; c=d"));
    assert_eq!(saved.ua.as_deref(), Some("UA2"));
    for bad in [
        json!({"cookie": "bad\nvalue"}),
        json!({"cookie": ""}),
        json!({"cookie": "ok=1", "ua": "bad\r\nua"}),
    ] {
        let (status, _, body) = server
            .post(&admin, &format!("/api/v1/site/cookie/{site_a}/set"), bad)
            .await;
        assert_eq!(status, 422, "bad cookie expected 422: {body}");
    }
    let (status, _, _) = server
        .post(
            &admin,
            "/api/v1/site/cookie/999999/set",
            json!({"cookie": "a=b"}),
        )
        .await;
    assert_eq!(status, 404);
    let (status, _, _) = server
        .post(
            &alice,
            &format!("/api/v1/site/cookie/{site_a}/set"),
            json!({"cookie": "a=b"}),
        )
        .await;
    assert_eq!(status, 403);

    // 连通性测试：成功时 success=true 且记录站点统计。
    let (status, _, body) = server
        .get(&admin, &format!("/api/v1/site/test/{site_a}"))
        .await;
    assert_eq!(status, 200, "test site: {body}");
    assert_eq_success(&body, true);
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    assert_eq!(body["data"], Value::Null);
    let (status, _, _) = server
        .get(&alice, &format!("/api/v1/site/test/{site_a}"))
        .await;
    assert_eq!(status, 403);
    let (status, _, _) = server.get(&admin, "/api/v1/site/test/999999").await;
    assert_eq!(status, 404);

    // 统计仅超管可读；普通用户 403。
    let (status, _, _) = server.get(&alice, "/api/v1/site/statistic").await;
    assert_eq!(status, 403);
    let (status, _, _) = server
        .get(&alice, "/api/v1/site/statistic/mock.example")
        .await;
    assert_eq!(status, 403);

    // 全量统计：分页头 + 记录字段。
    let (status, headers, body) = server.get(&admin, "/api/v1/site/statistic").await;
    assert_eq!(status, 200, "statistics: {body}");
    let stats = body["data"].as_array().expect("stat array");
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0]["domain"], json!("mock.example"));
    assert!(stats[0]["success"].as_i64().unwrap_or(0) >= 1);
    assert_eq!(stats[0].get("id"), None);
    assert_eq!(header(&headers, "x-total-count"), Some("1"));
    assert_eq!(header(&headers, "x-result-count"), Some("1"));

    // 单站点统计：路径参数支持完整 URL 并归一化。
    let (status, _, body) = server
        .get(&admin, "/api/v1/site/statistic/mock.example")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["domain"], json!("mock.example"));
    let (status, _, body) = server
        .get(
            &admin,
            "/api/v1/site/statistic/https%3A%2F%2Fmock.example%2Fpath",
        )
        .await;
    assert_eq!(status, 200, "statistic wildcard: {body}");
    assert_eq!(body["data"]["domain"], json!("mock.example"));
    let (status, _, _) = server
        .get(&admin, "/api/v1/site/statistic/missing.example")
        .await;
    assert_eq!(status, 404);

    // 资源浏览：登录用户可用；缺失站点 404；非法分页 422。
    let (status, _, body) = server
        .get(
            &alice,
            &format!("/api/v1/site/resource/{site_a}?keyword=Fight&mtype=movie&cat=1&page=0"),
        )
        .await;
    assert_eq!(status, 200, "browse: {body}");
    let torrents = body["data"].as_array().expect("torrent array");
    assert!(!torrents.is_empty());
    assert!(torrents[0]["title"].as_str().is_some());
    assert!(torrents[0].get("site_cookie").is_none());
    assert_eq!(server.mock.search_hits.load(Ordering::SeqCst), 1);
    let (status, _, _) = server.get(&alice, "/api/v1/site/resource/999999").await;
    assert_eq!(status, 404);

    // 非超管浏览停用站点 -> 403；超管不受限。
    let inactive_site = server
        .create_site(
            &admin,
            "inactive-browse.example",
            server.site_body("Inactive Browse", "inactive-browse.example", false),
        )
        .await;
    let (status, _, _) = server
        .get(&alice, &format!("/api/v1/site/resource/{inactive_site}"))
        .await;
    assert_eq!(status, 403);
    let (status, _, body) = server
        .get(&admin, &format!("/api/v1/site/resource/{inactive_site}"))
        .await;
    assert_eq!(status, 200, "admin browse inactive: {body}");
    let (status, _, body) = server
        .get(&alice, &format!("/api/v1/site/resource/{site_a}?page=-1"))
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "page"]);
    let (status, _, _) = server
        .get_anon(&format!("/api/v1/site/resource/{site_a}"))
        .await;
    assert_eq!(status, 401);

    server.stop().await;
}

fn assert_eq_success(body: &Value, expected: bool) {
    assert_eq!(body["success"], json!(expected), "body: {body}");
}

#[tokio::test]
async fn site_cookiecloud_sync_and_missing_config() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    let _site = server
        .create_site(
            &admin,
            "mock.example",
            server.site_body("Mock Site", "mock.example", true),
        )
        .await;

    // 配置缺失 -> 400 固定消息。
    let (status, _, body) = server
        .post(&admin, "/api/v1/site/cookiecloud", json!({}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["message"], json!("CookieCloud参数不正确"));
    let (status, _, _) = server
        .post(&alice, "/api/v1/site/cookiecloud", json!({}))
        .await;
    assert_eq!(status, 403);

    // 配置本地 Mock CookieCloud 后同步 Cookie。
    server
        .set_setting(
            &admin,
            "COOKIECLOUD_HOST",
            json!(format!("http://{}", server.cookiecloud_addr)),
        )
        .await;
    server
        .set_setting(&admin, "COOKIECLOUD_KEY", json!(CC_KEY))
        .await;
    server
        .set_setting(&admin, "COOKIECLOUD_PASSWORD", json!(CC_PASSWORD))
        .await;
    server
        .set_setting(
            &admin,
            "COOKIECLOUD_BLACKLIST",
            json!(["ignored.example", "another.example"]),
        )
        .await;

    let (status, _, body) = server
        .post(&admin, "/api/v1/site/cookiecloud", json!({}))
        .await;
    assert_eq!(status, 200, "cookiecloud: {body}");
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["message"], json!("CookieCloud同步任务已启动！"));
    let site = server
        .state
        .sites
        .get_by_domain("mock.example")
        .await
        .expect("lookup")
        .expect("site");
    assert_eq!(site.cookie.as_deref(), Some(CC_COOKIE));

    // 兼容的 GET 入口同样可用。
    let (status, _, body) = server.get(&admin, "/api/v1/site/cookiecloud").await;
    assert_eq!(status, 200, "cookiecloud GET: {body}");
    assert_eq!(body["success"], json!(true));

    server.stop().await;
}

#[tokio::test]
async fn search_title_last_context_and_validation() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    let site_id = server
        .create_site(
            &admin,
            "mock.example",
            server.site_body("Mock Site", "mock.example", true),
        )
        .await;

    // 未认证被拒绝。
    let (status, _, _) = server.get_anon("/api/v1/search/title").await;
    assert_eq!(status, 401);

    // 首次搜索前：last 为空列表，last/context 为空上下文对象。
    let (status, headers, body) = server.get(&alice, "/api/v1/search/last").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"], json!([]));
    assert_eq!(header(&headers, "x-total-count"), Some("0"));
    let (status, _, body) = server.get(&alice, "/api/v1/search/last/context").await;
    assert_eq!(status, 200);
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["data"]["params"], json!({}));
    assert_eq!(body["data"]["results"], json!([]));
    assert_eq!(body["data"]["diagnostics"], Value::Null);

    // 一次性标题搜索。
    let (status, headers, body) = server
        .get(&alice, "/api/v1/search/title?keyword=Fight%20Club")
        .await;
    assert_eq!(status, 200, "title search: {body}");
    let results = body["data"].as_array().expect("result array");
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .any(|item| title_of(item).contains("Fight Club"))
    );
    assert!(results[0]["score"].is_number());
    assert!(results[0]["score_breakdown"].is_object());
    assert!(results[0].get("site_cookie").is_none());
    assert!(!body.to_string().contains("site_cookie"));
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-result-count"), Some("2"));
    assert_eq!(header(&headers, "x-page"), Some("0"));

    // 最近结果：page/count 均省略 -> 完整列表（page=1，page_size=长度）；
    // 任一提供时按 1-based 分页，page=0 -> 422。
    let (status, headers, body) = server.get(&alice, "/api/v1/search/last").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"].as_array().expect("array").len(), 2);
    assert_eq!(header(&headers, "x-page"), Some("1"));
    assert_eq!(header(&headers, "x-page-size"), Some("2"));
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    let (status, _, body0) = server.get(&alice, "/api/v1/search/last?page=0").await;
    assert_eq!(status, 422);
    assert_validation(&body0, &["query", "page"]);
    let (status, _, body0) = server
        .get(&alice, "/api/v1/search/last?page=1&count=20")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body0["data"], body["data"]);
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/last?page=2&count=1")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"].as_array().expect("array").len(), 1);
    let (status, _, body) = server.get(&alice, "/api/v1/search/last?count=201").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "count"]);
    let (status, _, body) = server.get(&alice, "/api/v1/search/last?page=-1").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "page"]);

    // 最近上下文：参数、结果与诊断。
    let (status, _, body) = server.get(&alice, "/api/v1/search/last/context").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["params"]["keyword"], json!("Fight Club"));
    let context_results = body["data"]["results"].as_array().expect("context results");
    assert_eq!(context_results.len(), 2);
    assert!(body["data"]["diagnostics"].is_object());
    assert_eq!(body["data"]["diagnostics"]["scope"], json!("search"));

    // 用户隔离：管理员没有 alice 的最近搜索。
    let (status, _, body) = server.get(&admin, "/api/v1/search/last").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"], json!([]));
    let (status, _, body) = server.get(&admin, "/api/v1/search/last/context").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["params"], json!({}));
    assert_eq!(body["data"]["results"], json!([]));
    assert_eq!(body["data"]["diagnostics"], Value::Null);

    // 校验：sites 必须是逗号分隔正整数，page 必须 >= 0。
    for path in [
        "/api/v1/search/title?sites=abc",
        "/api/v1/search/title?sites=1,abc",
        "/api/v1/search/title?sites=0",
        "/api/v1/search/title?page=-1",
        "/api/v1/search/title?page=100001",
    ] {
        let (status, _, body) = server.get(&alice, path).await;
        assert_eq!(status, 422, "path {path} expected 422: {body}");
        let issues = body["data"].as_array().expect("issues");
        assert!(!issues.is_empty());
    }
    let (status, _, _) = server.get(&alice, "/api/v1/search/title?page=abc").await;
    assert_eq!(status, 422);

    // mtype 严格枚举：规范值/别名通过，其它 422。
    let (status, _, body) = server.get(&alice, "/api/v1/search/title?mtype=anime").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "mtype"]);
    for mtype in [
        "movie",
        "tv",
        "film",
        "series",
        "collection",
        "unknown",
        "music",
        "电影",
        "电视剧",
        "音乐",
        "系列",
        "未知",
    ] {
        let (status, _, body) = server
            .get(&alice, &format!("/api/v1/search/title?mtype={mtype}"))
            .await;
        assert_eq!(status, 200, "mtype {mtype}: {body}");
    }
    // 透传标志：boolish 1/0 与 true/false 均可，非法 422。
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/title?keyword=Fight&manual_paging=true&include_candidates=0&source=web&music_type=album",
        )
        .await;
    assert_eq!(status, 200, "flags accepted: {body}");
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/title?manual_paging=maybe")
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "manual_paging"]);
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/title?include_candidates=yes")
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "include_candidates"]);
    let long_music_type = "m".repeat(33);
    let (status, _, body) = server
        .get(
            &alice,
            &format!("/api/v1/search/title?music_type={long_music_type}"),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "music_type"]);

    // sites 过滤：只搜指定站点；未知站点 -> 空结果。
    let (status, _, body) = server
        .get(&alice, &format!("/api/v1/search/title?sites={site_id}"))
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"].as_array().expect("array").len(), 2);
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/title?sites=999999")
        .await;
    assert_eq!(status, 200);
    assert_eq_empty_array(&body);

    // 关键词可省略（站点首页浏览）。
    let (status, _, _) = server.get(&alice, "/api/v1/search/title").await;
    assert_eq!(status, 200);

    server.stop().await;
}

fn assert_eq_empty_array(body: &Value) {
    assert_eq!(
        body["data"].as_array().expect("array").len(),
        0,
        "body: {body}"
    );
}

#[tokio::test]
async fn search_media_with_mock_tmdb() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;
    server.configure_tmdb(&admin).await;

    let _site = server
        .create_site(
            &admin,
            "mock.example",
            server.site_body("Mock Site", "mock.example", true),
        )
        .await;

    let (status, headers, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&area=title",
        )
        .await;
    assert_eq!(status, 200, "media search: {body}");
    let results = body["data"].as_array().expect("result array");
    assert_eq!(results.len(), 2, "media results: {body}");
    let matched = results
        .iter()
        .find(|item| title_of(item).contains("Fight Club"))
        .expect("matched torrent");
    assert_eq!(matched["media_info"]["title"], json!("Fight Club"));
    assert_eq!(matched["media_info_is_target"], json!(true));
    assert!(matches!(
        matched["match_status"].as_str(),
        Some("matched" | "candidate")
    ));
    assert!(matched["match_reason"].is_string());
    // page/count 均省略 -> 完整列表，page=1，page_size=长度。
    assert_eq!(header(&headers, "x-page"), Some("1"));
    assert_eq!(header(&headers, "x-page-size"), Some("2"));
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-result-count"), Some("2"));

    // 集合分页由 server 完成（1-based；引擎返回全量）。
    let (status, headers, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&page=1&count=1",
        )
        .await;
    assert_eq!(status, 200, "media page 1: {body}");
    assert_eq!(body["data"].as_array().expect("array").len(), 1);
    assert_eq!(header(&headers, "x-page"), Some("1"));
    assert_eq!(header(&headers, "x-page-size"), Some("1"));
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-result-count"), Some("1"));
    let first = body["data"][0].clone();
    let (status, headers, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&page=2&count=1",
        )
        .await;
    assert_eq!(status, 200, "media page 2: {body}");
    assert_eq!(body["data"].as_array().expect("array").len(), 1);
    assert_eq!(header(&headers, "x-page"), Some("2"));
    assert_ne!(body["data"][0], first);
    // 仅 count 时 page 缺省 1；page=0 -> 422（1-based）。
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&count=1",
        )
        .await;
    assert_eq!(status, 200, "media count only: {body}");
    assert_eq!(body["data"].as_array().expect("array").len(), 1);
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&page=0&count=1",
        )
        .await;
    assert_eq!(status, 422, "media page 0: {body}");
    assert_validation(&body, &["query", "page"]);

    // 参数校验。
    let (status, _, body) = server.get(&alice, "/api/v1/search/media/550").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "media_source"]);
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/media/550?media_source=imdb")
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "media_source"]);
    // themoviedb（规范名）与 tmdb 别名、mtype 别名均可。
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=themoviedb&mtype=film",
        )
        .await;
    assert_eq!(status, 200, "themoviedb alias: {body}");
    assert!(!body["data"].as_array().expect("array").is_empty());
    let (status, _, _) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=TMDB&mtype=电影",
        )
        .await;
    assert_eq!(status, 200);
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=anime",
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "mtype"]);
    // 透传标志：boolish 1/0 与 true/false 均可，非法 422。
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&manual_paging=1&include_candidates=true&source=web&music_type=recording",
        )
        .await;
    assert_eq!(status, 200, "flags accepted: {body}");
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&manual_paging=yes",
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "manual_paging"]);
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&mtype=movie&include_candidates=2",
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "include_candidates"]);
    let long_source = "a".repeat(129);
    let (status, _, body) = server
        .get(
            &alice,
            &format!("/api/v1/search/media/550?media_source=tmdb&mtype=movie&source={long_source}"),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "source"]);
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&season=abc",
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "season"]);
    let (status, _, body) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&count=201",
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "count"]);
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/media/550?media_source=tmdb&page=-1")
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "page"]);
    let (status, _, _) = server
        .get(
            &alice,
            "/api/v1/search/media/550?media_source=tmdb&sites=abc",
        )
        .await;
    assert_eq!(status, 422);

    // 最近搜索上下文记录媒体搜索参数与结果。
    let (status, _, body) = server.get(&alice, "/api/v1/search/last/context").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["params"]["media_source"], json!("tmdb"));
    assert_eq!(body["data"]["params"]["media_id"], json!("550"));
    assert!(
        !body["data"]["results"]
            .as_array()
            .expect("array")
            .is_empty()
    );

    server.stop().await;
}

#[tokio::test]
async fn sse_stream_auth_events_isolation_cancel_and_cap() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    let fast_site = server
        .create_site(
            &admin,
            "mock.example",
            server.site_body("Mock Site", "mock.example", true),
        )
        .await;

    // 慢站：timeout=3（引擎下限），用于证明快站结果不被慢站阻塞。
    let mut slow_body = server.site_body("Slow Site", "slow.example", true);
    slow_body["timeout"] = json!(3);
    slow_body["note"] =
        json!({"schema": "json", "search_path": "/api/slow?search={keyword}&page={page}"});
    let slow_site = server.create_site(&admin, "slow.example", slow_body).await;

    // 取消证明专用慢站：timeout=15s，远大于快站结果与断连后 active 归零断言窗口，
    // 因此 active 归零只能来自客户端断开导致的取消，而不是等待站点超时。
    let mut cancel_body = server.site_body("Cancel Site", "cancel.example", true);
    cancel_body["timeout"] = json!(15);
    cancel_body["note"] =
        json!({"schema": "json", "search_path": "/api/slow?search={keyword}&page={page}"});
    let cancel_site = server
        .create_site(&admin, "cancel.example", cancel_body)
        .await;

    // Bearer-only（无资源 Cookie）被拒绝。
    let response = server
        .client
        .get(format!(
            "{}/api/v1/search/title/stream?keyword=Fight",
            server.base
        ))
        .bearer_auth(&alice.token)
        .send()
        .await
        .expect("bearer-only SSE request");
    assert_eq!(response.status().as_u16(), 401);
    let response = server
        .client
        .get(format!(
            "{}/api/v1/search/media/550/stream?media_source=tmdb",
            server.base
        ))
        .bearer_auth(&alice.token)
        .send()
        .await
        .expect("bearer-only media SSE request");
    assert_eq!(response.status().as_u16(), 401);

    // 非法媒体 ID：prepare 阶段直接返回 422 JSON（不是 200 空流）。
    let response = server
        .client
        .get(format!(
            "{}/api/v1/search/media/not-a-number/stream?media_source=tmdb",
            server.base
        ))
        .header("cookie", &alice.cookie)
        .send()
        .await
        .expect("invalid media id SSE request");
    assert_eq!(response.status().as_u16(), 422);
    assert!(
        header(response.headers(), "content-type")
            .is_some_and(|value| value.starts_with("application/json"))
    );
    let body: Value = response.json().await.expect("422 JSON body");
    assert_eq!(body["success"], json!(false));
    assert!(body["data"].is_array());

    // 不存在的媒体 ID：prepare 失败 -> 404/502 JSON（同样不是 200 空流）。
    let response = server
        .client
        .get(format!(
            "{}/api/v1/search/media/999999/stream?media_source=tmdb&mtype=movie",
            server.base
        ))
        .header("cookie", &alice.cookie)
        .send()
        .await
        .expect("missing media SSE request");
    let status = response.status().as_u16();
    assert!(
        status == 404 || status == 502,
        "missing media should be 404/502 JSON, got {status}"
    );
    assert!(
        header(response.headers(), "content-type")
            .is_some_and(|value| value.starts_with("application/json"))
    );

    // 仅资源 Cookie：200 + SSE 头 + start/site/result/done 顺序。
    let response = server
        .sse(
            &alice.cookie,
            &format!("/api/v1/search/title/stream?keyword=Fight&sites={fast_site}"),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    assert!(
        header(response.headers(), "content-type")
            .is_some_and(|value| value.starts_with("text/event-stream"))
    );
    assert_eq!(
        header(response.headers(), "cache-control"),
        Some("no-cache")
    );
    assert_eq!(header(response.headers(), "x-accel-buffering"), Some("no"));
    assert_eq!(header(response.headers(), "connection"), Some("keep-alive"));
    let mut stream = SseStream::new(response);
    let events = stream.collect_until_done(Duration::from_secs(10)).await;
    assert_eq!(
        sse_names(&events),
        vec!["start", "site", "result", "done"],
        "events: {events:?}"
    );
    assert!(
        !stream.saw_named_event,
        "SSE frames must be default data-only messages without event: names"
    );
    let start = &events[0].1;
    assert_eq!(start["type"], json!("start"));
    assert_eq!(start["scope"], json!("search"));
    assert_eq!(start["total_sites"], json!(1));
    assert!(start["search_id"].is_string());
    let site_event = &events[1].1;
    assert_eq!(site_event["page"]["site_name"], json!("Mock Site"));
    assert_eq!(site_event["page"]["page"], json!(0));
    let result_event = &events[2].1;
    assert!(result_event["site"].is_object());
    assert_eq!(
        result_event["results"].as_array().expect("results").len(),
        2
    );
    assert!(result_event["diagnostics"].is_object());
    let done = &events[3].1;
    assert_eq!(done["search_id"], start["search_id"]);
    assert_eq!(done["results"].as_array().expect("done results").len(), 2);
    assert!(done["diagnostics"]["searched_sites"].is_array());

    // 慢站不阻塞快站：快站 result 先到，慢站超时后 done 收尾。
    let response = server
        .sse(
            &alice.cookie,
            &format!("/api/v1/search/title/stream?keyword=Fight&sites={fast_site},{slow_site}"),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = SseStream::new(response);
    let started = tokio::time::Instant::now();
    let mut saw_fast_result = false;
    let mut saw_done = false;
    while let Some((name, value)) = stream.next(Duration::from_secs(8)).await {
        if name == "result"
            && value["site"]["site_name"] == json!("Mock Site")
            && !value["results"].as_array().expect("array").is_empty()
        {
            saw_fast_result = true;
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "fast site result was blocked by slow site: {:?}",
                started.elapsed()
            );
        }
        if name == "done" {
            saw_done = true;
            assert_eq!(value["results"].as_array().expect("done results").len(), 2);
            break;
        }
    }
    assert!(saw_fast_result, "fast site result was not streamed");
    assert!(saw_done, "stream did not finish after slow site timeout");

    // 客户端断开：SSE 响应体被丢弃 -> 慢站在途请求被取消（守卫 Drop）。
    // 该慢站 timeout=15s，远大于下方归零断言窗口，排除“等待超时”的解释。
    let response = server
        .sse(
            &alice.cookie,
            &format!("/api/v1/search/title/stream?keyword=Fight&sites={cancel_site}"),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = SseStream::new(response);
    let start = stream.next(Duration::from_secs(5)).await;
    assert_eq!(start.as_ref().map(|(name, _)| name.as_str()), Some("start"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while server.mock.slow_active.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow site request was never issued"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(stream);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.mock.slow_active.load(Ordering::SeqCst) != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow site request was not cancelled after client disconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // 许可随流状态释放。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while server.state.sse_semaphore.available_permits() != 16 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "SSE permit was not released after disconnect"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 并发上限：占满 16 个许可后返回 429 + Retry-After。
    let mut permits = Vec::new();
    while let Ok(permit) = server.state.sse_semaphore.clone().try_acquire_owned() {
        permits.push(permit);
    }
    assert_eq!(permits.len(), 16);
    let response = server
        .client
        .get(format!(
            "{}/api/v1/search/title/stream?keyword=Fight",
            server.base
        ))
        .header("cookie", &alice.cookie)
        .send()
        .await
        .expect("capped SSE request");
    assert_eq!(response.status().as_u16(), 429);
    assert_eq!(header(response.headers(), "retry-after"), Some("1"));
    let body: Value = response.json().await.expect("429 JSON");
    assert_eq!(body["success"], json!(false));
    assert_eq!(body["message"], json!("SSE 并发已满，请稍后重试"));
    drop(permits);

    // 释放许可后恢复正常（只选快站，避免 15s 取消专用慢站拖长用例）。
    let response = server
        .sse(
            &alice.cookie,
            &format!("/api/v1/search/title/stream?keyword=Fight&sites={fast_site}"),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = SseStream::new(response);
    let events = stream.collect_until_done(Duration::from_secs(10)).await;
    assert_eq!(sse_names(&events).last(), Some(&"done"));

    // 媒体 SSE（资源 Cookie）也能完成完整事件流。
    server.configure_tmdb(&admin).await;
    let response = server
        .sse(
            &alice.cookie,
            &format!(
                "/api/v1/search/media/550/stream?media_source=tmdb&mtype=movie&sites={fast_site}"
            ),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    let mut stream = SseStream::new(response);
    let events = stream.collect_until_done(Duration::from_secs(10)).await;
    let names = sse_names(&events);
    assert_eq!(names.first(), Some(&"start"));
    assert_eq!(names.last(), Some(&"done"));
    let done = events.last().expect("done event");
    assert!(!done.1["results"].as_array().expect("results").is_empty());

    server.stop().await;
}

#[tokio::test]
async fn sse_slow_consumer_deadline_releases_permit_and_cancels_upstream() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    let mut slow_body = server.site_body("Slow Site", "slow.example", true);
    slow_body["timeout"] = json!(15);
    slow_body["note"] =
        json!({"schema": "json", "search_path": "/api/slow?search={keyword}&page={page}"});
    let slow_site = server.create_site(&admin, "slow.example", slow_body).await;
    server
        .state
        .sse_absolute_timeout_ms
        .store(800, Ordering::SeqCst);

    let mut response = server
        .sse(
            &alice.cookie,
            &format!("/api/v1/search/title/stream?keyword=Fight&sites={slow_site}"),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    // 读取首个 chunk 后保持响应体存活但不再读取：模拟慢消费者/背压。
    let first = tokio::time::timeout(Duration::from_secs(3), response.chunk())
        .await
        .expect("first SSE chunk arrives in time")
        .expect("first SSE chunk is readable")
        .expect("first SSE chunk is non-empty");
    assert!(!first.is_empty());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while server.mock.slow_active.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow upstream request was never issued"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 不轮询响应体，固定墙钟 deadline 仍应释放 SSE permit 并取消上游请求。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let permits = server.state.sse_semaphore.available_permits();
        let active = server.mock.slow_active.load(Ordering::SeqCst);
        if permits == 16 && active == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow consumer did not release permit/upstream: permits={permits}, active={active}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(server.mock.slow_hits.load(Ordering::SeqCst) > 0);

    // 驱动任务退出后仍可排空已入队事件，并看到补发的 stream_timeout。
    let mut tail = String::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(2), response.chunk()).await {
            Ok(Ok(Some(chunk))) => tail.push_str(&String::from_utf8_lossy(chunk.as_ref())),
            Ok(Ok(None)) | Err(_) => break,
            Ok(Err(_)) => break,
        }
    }
    assert!(
        tail.contains("stream_timeout"),
        "expected timeout event in remaining SSE body: {tail}"
    );
    drop(response);
    server.stop().await;
}

#[tokio::test]
async fn sse_full_channel_slow_consumer_still_receives_timeout_terminal() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;

    let mut site_ids = Vec::new();
    for index in 0..5 {
        let mut body = server.site_body(
            &format!("Fast Site {index}"),
            &format!("fast-{index}.example"),
            true,
        );
        body["timeout"] = json!(5);
        site_ids.push(
            server
                .create_site(&admin, &format!("fast-{index}.example"), body)
                .await,
        );
    }
    let mut slow_body = server.site_body("Slow Site", "slow.example", true);
    slow_body["timeout"] = json!(15);
    slow_body["note"] =
        json!({"schema": "json", "search_path": "/api/slow?search={keyword}&page={page}"});
    let slow_site = server.create_site(&admin, "slow.example", slow_body).await;
    site_ids.push(slow_site);
    let sites_param = site_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    server
        .state
        .sse_absolute_timeout_ms
        .store(1_500, Ordering::SeqCst);

    let mut response = server
        .sse(
            &alice.cookie,
            &format!("/api/v1/search/title/stream?keyword=Fight&sites={sites_param}"),
        )
        .await;
    assert_eq!(response.status().as_u16(), 200);
    let first = tokio::time::timeout(Duration::from_secs(3), response.chunk())
        .await
        .expect("first SSE chunk arrives in time")
        .expect("first SSE chunk is readable")
        .expect("first SSE chunk is non-empty");
    assert!(!first.is_empty());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while server.mock.slow_active.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow upstream request was never issued"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let permits = server.state.sse_semaphore.available_permits();
        let active = server.mock.slow_active.load(Ordering::SeqCst);
        if permits == 16 && active == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow consumer did not release permit/upstream: permits={permits}, active={active}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 慢消费者未读取期间 channel 已被非终止事件填满；保留槽位必须仍能送达终止事件。
    let mut tail = String::new();
    while let Ok(Ok(Some(chunk))) =
        tokio::time::timeout(Duration::from_secs(2), response.chunk()).await
    {
        tail.push_str(&String::from_utf8_lossy(chunk.as_ref()));
    }
    assert!(
        tail.contains("stream_timeout"),
        "full channel dropped timeout terminal: {tail}"
    );
    drop(response);
    server.stop().await;
}

#[tokio::test]
async fn torrent_cache_list_delete_clear_and_reidentify() {
    let server = TestServer::start().await;
    let admin = server.init_admin().await;
    let alice = server.create_user(&admin, "alice", ALICE_PASSWORD).await;
    server.configure_tmdb(&admin).await;

    let _site = server
        .create_site(
            &admin,
            "mock.example",
            server.site_body("Mock Site", "mock.example", true),
        )
        .await;

    // 普通用户不可访问。
    let (status, _, _) = server.get(&alice, "/api/v1/torrent/cache").await;
    assert_eq!(status, 403);

    // 空缓存。
    let (status, headers, body) = server.get(&admin, "/api/v1/torrent/cache").await;
    assert_eq!(status, 200, "empty cache: {body}");
    assert_eq!(body["data"]["count"], json!(0));
    assert_eq!(body["data"]["sites"], json!(0));
    assert_eq!(body["data"]["data"], json!([]));
    assert_eq!(body["data"]["total"], json!(0));
    assert_eq!(body["data"]["site_names"], json!([]));
    assert_eq!(header(&headers, "x-total-count"), Some("0"));

    // 触发一次搜索以写入种子缓存。
    let (status, _, body) = server
        .get(&alice, "/api/v1/search/title?keyword=Fight")
        .await;
    assert_eq!(status, 200, "search: {body}");

    let (status, headers, body) = server.get(&admin, "/api/v1/torrent/cache").await;
    assert_eq!(status, 200, "cache: {body}");
    let data = &body["data"];
    assert_eq!(data["count"], json!(2));
    assert_eq!(data["sites"], json!(1));
    assert_eq!(data["total"], json!(2));
    assert_eq!(data["site_names"], json!(["Mock Site"]));
    let items = data["data"].as_array().expect("cache items");
    assert_eq!(items.len(), 2);
    let first = &items[0];
    let domain = first["domain"].as_str().expect("cache domain").to_owned();
    assert!(!domain.is_empty());
    assert!(first["hash"].as_str().is_some_and(|hash| hash.len() == 64));
    assert!(
        first["title"]
            .as_str()
            .is_some_and(|title| title.contains("Fight Club"))
    );
    assert_eq!(first["site_name"], json!("Mock Site"));
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-page"), Some("1"));
    // page/count 均省略 -> 不切片，page_size 为完整长度。
    assert_eq!(header(&headers, "x-page-size"), Some("2"));

    // 过滤与 brief。
    let (status, _, body) = server
        .get(&admin, "/api/v1/torrent/cache?title=FIGHT")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], json!(2));
    let (status, _, body) = server
        .get(&admin, "/api/v1/torrent/cache?title=nomatch-zzz")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], json!(0));
    assert_eq!(body["data"]["data"], json!([]));
    assert_eq!(body["data"]["count"], json!(2));
    let (status, _, body) = server
        .get(&admin, "/api/v1/torrent/cache?site=Mock%20Site")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], json!(2));
    let (status, _, body) = server
        .get(&admin, "/api/v1/torrent/cache?site=Other%20Site")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], json!(0));
    let (status, _, body) = server.get(&admin, "/api/v1/torrent/cache?brief=true").await;
    assert_eq!(status, 200);
    for item in body["data"]["data"].as_array().expect("items") {
        let description = item["description"].as_str().unwrap_or_default();
        assert!(description.chars().count() <= 200);
    }

    // 分页与参数校验。
    let (status, headers, body) = server
        .get(&admin, "/api/v1/torrent/cache?page=2&count=1")
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["data"].as_array().expect("items").len(), 1);
    assert_eq!(header(&headers, "x-page"), Some("2"));
    assert_eq!(header(&headers, "x-page-size"), Some("1"));
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    let (status, _, body) = server.get(&admin, "/api/v1/torrent/cache?count=201").await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "count"]);
    let (status, _, _) = server.get(&admin, "/api/v1/torrent/cache?page=0").await;
    assert_eq!(status, 422);
    let (status, _, _) = server
        .get(&admin, "/api/v1/torrent/cache?brief=notabool")
        .await;
    assert_eq!(status, 422);

    // 重新识别：显式媒体身份需要成对出现。
    let hash = first["hash"].as_str().expect("hash").to_owned();
    let (status, _, body) = server
        .post(
            &admin,
            &format!("/api/v1/torrent/cache/reidentify/{domain}/{hash}?media_source=tmdb"),
            json!({}),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "media_id"]);
    let (status, _, body) = server
        .post(
            &admin,
            &format!("/api/v1/torrent/cache/reidentify/{domain}/{hash}?media_id=550"),
            json!({}),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "media_source"]);
    let (status, _, body) = server
        .post(
            &admin,
            &format!(
                "/api/v1/torrent/cache/reidentify/{domain}/{hash}?media_source=imdb&media_id=550"
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, 422);
    assert_validation(&body, &["query", "media_source"]);
    let (status, _, _) = server
        .post(
            &admin,
            &format!(
                "/api/v1/torrent/cache/reidentify/{domain}/deadbeef?media_source=tmdb&media_id=550"
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, 404);
    let (status, _, body) = server
        .post(
            &admin,
            &format!(
                "/api/v1/torrent/cache/reidentify/{domain}/{hash}?media_source=tmdb&media_id=550"
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, 200, "reidentify: {body}");
    assert_eq!(body["data"]["media_name"], json!("Fight Club"));
    assert_eq!(body["data"]["media_source"], json!("tmdb"));
    assert_eq!(body["data"]["media_id"], json!("550"));
    assert_eq!(body["data"]["media_type"], json!("电影"));
    // themoviedb（规范名）别名同样可用。
    let (status, _, body) = server
        .post(
            &admin,
            &format!(
                "/api/v1/torrent/cache/reidentify/{domain}/{hash}?media_source=themoviedb&media_id=550"
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, 200, "themoviedb reidentify: {body}");
    assert_eq!(body["data"]["media_source"], json!("tmdb"));
    let (status, _, body) = server
        .post(
            &alice,
            &format!(
                "/api/v1/torrent/cache/reidentify/{domain}/{hash}?media_source=tmdb&media_id=550"
            ),
            json!({}),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(body["success"], json!(false));

    // 单条删除：首次 200，重复删除 404。
    let (status, _, _) = server
        .delete(&admin, &format!("/api/v1/torrent/cache/{domain}/{hash}"))
        .await;
    assert_eq!(status, 200);
    let (status, _, body) = server.get(&admin, "/api/v1/torrent/cache").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["count"], json!(1));
    let (status, _, body) = server
        .delete(&admin, &format!("/api/v1/torrent/cache/{domain}/{hash}"))
        .await;
    assert_eq!(status, 404);
    assert_eq!(body["success"], json!(false));
    let (status, _, _) = server
        .delete(&alice, &format!("/api/v1/torrent/cache/{domain}/{hash}"))
        .await;
    assert_eq!(status, 403);
    let (status, _, _) = server.delete(&admin, "/api/v1/torrent/cache").await;
    assert_eq!(status, 200);
    let (status, _, body) = server.get(&admin, "/api/v1/torrent/cache").await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["count"], json!(0));
    assert_eq!(body["data"]["data"], json!([]));
    let (status, _, _) = server.delete(&alice, "/api/v1/torrent/cache").await;
    assert_eq!(status, 403);

    server.stop().await;
}
