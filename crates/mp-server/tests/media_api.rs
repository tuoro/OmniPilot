//! Phase 2 识别/刮削 REST API 端到端集成与红队回归测试。
//!
//! 使用真实 TCP 与本地 Mock TMDB/豆瓣服务覆盖 7 个端点、鉴权、分页契约、
//! media_source 过滤、错误语义、热重载、设置校验与路径误判回归。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use mp_core::AppConfig;
use mp_server::{AppState, build_app, init_state};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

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
        "omnipilot-media-api-{}-{label}-{id}",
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

fn hit(hits: &Arc<AtomicUsize>) {
    hits.fetch_add(1, Ordering::SeqCst);
}

fn tmdb_router(hits: Arc<AtomicUsize>) -> Router {
    Router::new()
        .route("/search/multi", get(tmdb_search_multi))
        .route("/search/movie", get(tmdb_search_movie))
        .route("/search/tv", get(tmdb_search_tv))
        .route("/movie/{id}", get(tmdb_movie))
        .route("/tv/{id}", get(tmdb_tv))
        .route("/tv/{id}/season/{season}", get(tmdb_season))
        .route(
            "/fail/{*rest}",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .with_state(hits)
}

async fn tmdb_search_multi(State(hits): State<Arc<AtomicUsize>>) -> Json<Value> {
    hit(&hits);
    Json(json!({
        "page": 1, "total_pages": 1, "total_results": 2,
        "results": [tmdb_movie_value(), tmdb_tv_value()]
    }))
}

async fn tmdb_search_movie(State(hits): State<Arc<AtomicUsize>>) -> Json<Value> {
    hit(&hits);
    Json(json!({
        "page": 1, "total_pages": 1, "total_results": 1,
        "results": [tmdb_movie_value()]
    }))
}

async fn tmdb_search_tv(State(hits): State<Arc<AtomicUsize>>) -> Json<Value> {
    hit(&hits);
    Json(json!({
        "page": 1, "total_pages": 1, "total_results": 1,
        "results": [tmdb_tv_value()]
    }))
}

fn tmdb_movie_value() -> Value {
    json!({
        "id": 550, "media_type": "movie", "title": "Fight Club",
        "original_title": "Fight Club", "release_date": "1999-10-15",
        "overview": "Insomnia and soap.", "poster_path": "/poster.jpg",
        "backdrop_path": "/backdrop.jpg", "vote_average": 8.4,
        "genre_ids": [18, 53]
    })
}

fn tmdb_tv_value() -> Value {
    json!({
        "id": 1396, "media_type": "tv", "name": "Breaking Bad",
        "title": "Breaking Bad", "original_name": "Breaking Bad",
        "original_title": "Breaking Bad", "first_air_date": "2008-01-20",
        "release_date": "2008-01-20", "overview": "A chemistry teacher turns to crime.",
        "poster_path": "/bb-poster.jpg", "backdrop_path": "/bb-backdrop.jpg",
        "vote_average": 9.3, "genre_ids": [18, 80]
    })
}

async fn tmdb_movie(
    State(hits): State<Arc<AtomicUsize>>,
    AxumPath(id): AxumPath<String>,
) -> Json<Value> {
    hit(&hits);
    let mut value = tmdb_movie_value();
    if let Some(object) = value.as_object_mut() {
        object.insert("imdb_id".to_owned(), json!("tt0137523"));
        object.insert("runtime".to_owned(), json!(139));
        object.insert("status".to_owned(), json!("Released"));
        object.insert("tagline".to_owned(), json!("Mischief. Mayhem. Soap."));
        object.insert("genres".to_owned(), json!([{"id": 18, "name": "Drama"}]));
        object.insert("title".to_owned(), json!(format!("Fight Club {id}")));
    }
    Json(value)
}

async fn tmdb_tv(
    State(hits): State<Arc<AtomicUsize>>,
    AxumPath(id): AxumPath<String>,
) -> Json<Value> {
    hit(&hits);
    let mut value = tmdb_tv_value();
    if let Some(object) = value.as_object_mut() {
        object.insert("id".to_owned(), json!(id));
        object.insert("number_of_seasons".to_owned(), json!(5));
        object.insert("number_of_episodes".to_owned(), json!(62));
        object.insert("status".to_owned(), json!("Ended"));
        object.insert("tagline".to_owned(), json!("Remember my name."));
        object.insert("genres".to_owned(), json!([{"id": 18, "name": "Drama"}]));
        object.insert(
            "seasons".to_owned(),
            json!([
                {"id": 3577, "air_date": "2008-01-20", "episode_count": 7, "name": "Season 1",
                 "overview": "First season", "poster_path": "/s1.jpg", "season_number": 1, "vote_average": 8.9},
                {"id": 3578, "air_date": "2009-03-08", "episode_count": 13, "name": "Season 2",
                 "overview": "Second season", "poster_path": "/s2.jpg", "season_number": 2, "vote_average": 9.1}
            ]),
        );
    }
    Json(value)
}

async fn tmdb_season(
    State(hits): State<Arc<AtomicUsize>>,
    AxumPath((id, season)): AxumPath<(String, u32)>,
) -> Json<Value> {
    hit(&hits);
    Json(json!({
        "id": 3577, "air_date": "2008-01-20", "name": "Season 1",
        "overview": "First season", "poster_path": "/s1.jpg",
        "season_number": season, "vote_average": 8.9,
        "episodes": [
            {"id": 62085, "air_date": "2008-01-20", "episode_number": 1,
             "episode_type": "standard", "name": format!("Pilot {id}-{season}"),
             "overview": "Walter White starts cooking.", "runtime": 58,
             "season_number": season, "still_path": "/e1.jpg", "vote_average": 8.2},
            {"id": 62086, "air_date": "2008-01-27", "episode_number": 2,
             "episode_type": "standard", "name": "Cat's in the Bag...",
             "overview": "Second episode.", "runtime": 48,
             "season_number": season, "still_path": "/e2.jpg", "vote_average": 8.1}
        ]
    }))
}

fn douban_router(hits: Arc<AtomicUsize>) -> Router {
    Router::new()
        .route("/search/movie", get(douban_search))
        .route("/movie/{id}", get(douban_detail))
        .route("/tv/{id}", get(douban_tv_detail))
        .route(
            "/fail/{*rest}",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .with_state(hits)
}

async fn douban_search(State(hits): State<Arc<AtomicUsize>>) -> Json<Value> {
    hit(&hits);
    Json(json!({
        "total": 1, "count": 1, "start": 0,
        "subjects": [douban_value("1292052", "肖申克的救赎", "The Shawshank Redemption")]
    }))
}

async fn douban_detail(
    State(hits): State<Arc<AtomicUsize>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    hit(&hits);
    if id == "404" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(douban_value(
        &id,
        "肖申克的救赎",
        "The Shawshank Redemption",
    ))
    .into_response()
}

async fn douban_tv_detail(
    State(hits): State<Arc<AtomicUsize>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    hit(&hits);
    if id == "404" {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(douban_value(&id, "绝命毒师", "Breaking Bad")).into_response()
}

fn douban_value(id: &str, title: &str, original: &str) -> Value {
    json!({
        "id": id, "title": title, "original_title": original, "year": "1994",
        "rating": {"average": 9.7, "value": 9.7},
        "images": {"large": "https://img.example/poster.jpg", "medium": "https://img.example/poster.jpg"},
        "pic": "https://img.example/poster.jpg", "cover": "https://img.example/poster.jpg",
        "uri": format!("https://movie.douban.com/subject/{id}/"),
        "intro": "Two imprisoned men bond over a number of years.",
        "genres": ["剧情", "犯罪"], "pubdate": ["1994-09-10"],
        "duration": "142分钟", "episodes_count": 0, "type": "movie"
    })
}

struct TestServer {
    base: String,
    state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
    _dir: TempDir,
    _tmdb: MockServer,
    _douban: MockServer,
    tmdb_hits: Arc<AtomicUsize>,
    douban_hits: Arc<AtomicUsize>,
    client: reqwest::Client,
}

impl TestServer {
    async fn start() -> Self {
        let tmdb_hits = Arc::new(AtomicUsize::new(0));
        let douban_hits = Arc::new(AtomicUsize::new(0));
        let tmdb = spawn_mock(tmdb_router(Arc::clone(&tmdb_hits))).await;
        let douban = spawn_mock(douban_router(Arc::clone(&douban_hits))).await;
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
            _tmdb: tmdb,
            _douban: douban,
            tmdb_hits,
            douban_hits,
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

    async fn init_admin(&self) -> String {
        let response = self
            .client
            .post(format!("{}/api/v1/login/initialization", self.base))
            .json(&json!({
                "username": "admin",
                "password": "MediaApiAdminPass1!",
                "confirm_password": "MediaApiAdminPass1!",
                "api_key": "media-api-test-key-123456"
            }))
            .send()
            .await
            .expect("init request");
        assert_eq!(response.status().as_u16(), 200);
        let response = self
            .client
            .post(format!("{}/api/v1/login/access-token", self.base))
            .form(&json!({"username": "admin", "password": "MediaApiAdminPass1!"}))
            .send()
            .await
            .expect("login request");
        assert_eq!(response.status().as_u16(), 200);
        let value: Value = response.json().await.expect("token JSON");
        value["access_token"]
            .as_str()
            .expect("access token")
            .to_owned()
    }

    async fn try_set_setting(&self, token: &str, key: &str, value: Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}/api/v1/system/setting/{key}", self.base))
            .bearer_auth(token)
            .json(&value)
            .send()
            .await
            .expect("setting request");
        let status = response.status().as_u16();
        let body: Value = response.json().await.expect("setting JSON");
        (status, body)
    }

    async fn set_setting(&self, token: &str, key: &str, value: Value) {
        let (status, body) = self.try_set_setting(token, key, value).await;
        assert_eq!(status, 200, "setting {key} failed: {body}");
    }

    async fn configure_mocks(&self, token: &str) {
        self.set_setting(token, "TMDB_API_KEY", json!("test-key"))
            .await;
        self.set_setting(
            token,
            "TMDB_API_DOMAIN",
            json!(format!("http://{}", self._tmdb.addr)),
        )
        .await;
        self.set_setting(
            token,
            "DOUBAN_API_DOMAIN",
            json!(format!("http://{}", self._douban.addr)),
        )
        .await;
        self.set_setting(token, "DOUBAN_ENABLED", json!(true)).await;
    }

    async fn get(&self, token: &str, path: &str) -> (u16, HeaderMap, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .bearer_auth(token)
            .send()
            .await
            .expect("GET request");
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let value: Value = response.json().await.expect("JSON response");
        (status, headers, value)
    }

    fn reset_hits(&self) {
        self.tmdb_hits.store(0, Ordering::SeqCst);
        self.douban_hits.store(0, Ordering::SeqCst);
    }

    fn tmdb_hits(&self) -> usize {
        self.tmdb_hits.load(Ordering::SeqCst)
    }

    fn douban_hits(&self) -> usize {
        self.douban_hits.load(Ordering::SeqCst)
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn assert_eq_string_prefix(value: &Value, prefix: &str) {
    let text = value.as_str().expect("string value");
    assert!(
        text.starts_with(prefix),
        "expected {prefix:?} prefix, got {text:?}"
    );
}

#[tokio::test]
async fn media_recognize_scrape_and_validation_end_to_end() {
    let server = TestServer::start().await;
    let token = server.init_admin().await;

    // Unauthenticated access is rejected.
    let response = server
        .client
        .get(format!("{}/api/v1/media/recognize?title=Test", server.base))
        .send()
        .await
        .expect("unauth request");
    assert_eq!(response.status().as_u16(), 401);

    // No external key: local recognition still 200 with media_info null.
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize?title=Breaking.Bad.S01E01.2008.1080p.WEB-DL.H264.AAC",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["meta_info"]["season"], "S01");
    assert_eq!(body["data"]["meta_info"]["episode"], "E01");
    assert_eq!(body["data"]["meta_info"]["resource_pix"], "1080p");
    assert!(body["data"]["media_info"].is_null());

    // Explicit error semantics when no provider is configured.
    for path in [
        "/api/v1/media/search?title=Breaking&type=media",
        "/api/v1/douban/1292052",
        "/api/v1/media/douban:1292052",
        "/api/v1/tmdb/seasons/1396",
        "/api/v1/tmdb/1396/1",
    ] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 503, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }

    server.configure_mocks(&token).await;

    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize?title=Breaking.Bad.S01E01.2008.1080p.WEB-DL.H264.AAC",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["meta_info"]["season"], "S01");
    assert_eq!(body["data"]["media_info"]["title"], "Breaking Bad");
    assert_eq!(body["data"]["media_info"]["source"], "tmdb");

    // Custom words via query.
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize?title=Some.Release.2024&custom_words=Some%20%3D%3E%20Other",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["meta_info"]["en_name"], "Other Release");

    // Path recognition.
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize_file?path=/tv/Breaking%20Bad%20(2008)/Season%201/Breaking.Bad.S01E01.1080p.mkv",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["meta_info"]["season"], "S01");
    assert_eq!(body["data"]["meta_info"]["episode"], "E01");
    assert_eq!(body["data"]["meta_info"]["year"], "2008");
    assert!(body["data"]["media_info"].is_object());

    // Search with compatible pagination headers.
    let (status, headers, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=Breaking&type=tv&page=1&count=8",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    let results = body["data"].as_array().expect("search results array");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["title"], "Breaking Bad");
    assert_eq!(header(&headers, "x-total-count"), Some("1"));
    assert_eq!(header(&headers, "x-result-count"), Some("1"));
    assert_eq!(header(&headers, "x-page"), Some("1"));
    assert_eq!(header(&headers, "x-page-size"), Some("8"));

    // TMDB detail and Douban detail endpoints.
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/tmdb:1396?type_name=%E7%94%B5%E8%A7%86%E5%89%A7",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["title"], "Breaking Bad");
    assert_eq!(body["data"]["source"], "tmdb");
    assert_eq!(body["data"]["tmdb_id"], 1396);

    let (status, _, body) = server.get(&token, "/api/v1/douban/1292052").await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["title"], "肖申克的救赎");
    assert_eq!(body["data"]["source"], "douban");

    let (status, _, body) = server.get(&token, "/api/v1/media/douban:1292052").await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["title"], "肖申克的救赎");

    // TMDB season/episode endpoints.
    let (status, _, body) = server.get(&token, "/api/v1/tmdb/seasons/1396").await;
    assert_eq!(status, 200, "body: {body}");
    let seasons = body["data"].as_array().expect("seasons array");
    assert_eq!(seasons.len(), 2);
    assert_eq!(seasons[0]["season_number"], 1);

    let (status, _, body) = server.get(&token, "/api/v1/tmdb/1396/1").await;
    assert_eq!(status, 200, "body: {body}");
    let episodes = body["data"].as_array().expect("episodes array");
    assert_eq!(episodes.len(), 2);
    assert_eq!(episodes[0]["episode_number"], 1);
    assert_eq_string_prefix(&episodes[0]["name"], "Pilot 1396-1");

    // TMDB 5xx triggers automatic Douban fallback.
    server
        .set_setting(
            &token,
            "TMDB_API_DOMAIN",
            json!(format!("http://{}/fail", server._tmdb.addr)),
        )
        .await;
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=FallbackUnique&type=media&page=1&count=8",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    let results = body["data"].as_array().expect("fallback results");
    assert!(!results.is_empty(), "douban fallback must return results");
    assert_eq!(results[0]["source"], "douban");

    // Validation errors use the unified 422 ValidationIssue shape.
    let (status, _, body) = server.get(&token, "/api/v1/media/recognize").await;
    assert_eq!(status, 422);
    assert_eq!(body["success"], false);
    assert_eq!(body["message"], "请求参数不正确");
    assert!(
        body["data"]
            .as_array()
            .is_some_and(|issues| !issues.is_empty())
    );

    server.stop().await;
}

#[tokio::test]
async fn media_source_filter_search_type_and_request_limits() {
    let server = TestServer::start().await;
    let token = server.init_admin().await;
    server.configure_mocks(&token).await;

    // recognize with douban-only must not touch TMDB.
    server.reset_hits();
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize?title=Douban.Only.S01E01.1080p&media_source=douban",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["media_info"]["source"], "douban");
    assert_eq!(server.tmdb_hits(), 0, "douban-only recognize hit TMDB");
    assert!(server.douban_hits() > 0);

    // recognize_file with tmdb-only must not touch Douban.
    server.reset_hits();
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize_file?path=/tv/Show%20(2024)/Season%201/Show.S01E01.mkv&media_source=tmdb",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["media_info"]["source"], "tmdb");
    assert_eq!(
        server.douban_hits(),
        0,
        "tmdb-only recognize_file hit Douban"
    );

    // search with douban-only must not touch TMDB; repeated/comma filters work.
    server.reset_hits();
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=OnlyDoubanSearch&type=media&media_source=douban",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["source"], "douban");
    assert_eq!(server.tmdb_hits(), 0, "douban-only search hit TMDB");

    server.reset_hits();
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=OnlyTmdbSearch&type=media&media_source=tmdb",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["source"], "tmdb");
    assert_eq!(server.douban_hits(), 0, "tmdb-only search hit Douban");

    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=BothSources&type=media&media_source=tmdb&media_source=douban",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq_string_prefix(&body["data"][0]["title"], "Fight Club");

    for path in [
        "/api/v1/media/recognize?title=Test&media_source=invalid",
        "/api/v1/media/recognize_file?path=/a/b.mkv&media_source=invalid",
        "/api/v1/media/search?title=Test&media_source=invalid",
        "/api/v1/media/search?title=Test&type=invalid",
    ] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 422, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }

    for media_type in ["music", "collection", "person"] {
        let (status, _, body) = server
            .get(
                &token,
                &format!("/api/v1/media/search?title=Test&type={media_type}"),
            )
            .await;
        assert_eq!(status, 501, "type {media_type} body: {body}");
        assert_eq!(body["success"], false);
    }

    let (status, _, body) = server
        .get(&token, "/api/v1/media/search?title=MovieOnly&type=movie")
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["title"], "Fight Club");

    let (status, _, body) = server
        .get(&token, "/api/v1/media/search?title=TvOnly&type=tv")
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["title"], "Breaking Bad");

    // Invalid type_name is rejected consistently on both detail endpoints.
    for path in [
        "/api/v1/media/tmdb:1396?type_name=invalid",
        "/api/v1/douban/1292052?type_name=invalid",
    ] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 422, "path {path} body: {body}");
    }

    // Request size limits: subtitle, custom_words bytes and line count.
    let long_subtitle = "a".repeat(4097);
    let encoded_subtitle = url_encode(&long_subtitle);
    let (status, _, body) = server
        .get(
            &token,
            &format!("/api/v1/media/recognize?title=Test&subtitle={encoded_subtitle}"),
        )
        .await;
    assert_eq!(status, 422, "subtitle limit body: {body}");

    let long_words = "a".repeat(16 * 1024 + 1);
    let encoded_words = url_encode(&long_words);
    let (status, _, body) = server
        .get(
            &token,
            &format!("/api/v1/media/recognize?title=Test&custom_words={encoded_words}"),
        )
        .await;
    assert_eq!(status, 422, "custom_words byte limit body: {body}");

    let many_lines = (0..129)
        .map(|index| format!("w{index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let encoded_lines = url_encode(&many_lines);
    let (status, _, body) = server
        .get(
            &token,
            &format!("/api/v1/media/recognize?title=Test&custom_words={encoded_lines}"),
        )
        .await;
    assert_eq!(status, 422, "custom_words line limit body: {body}");

    // A trailing newline must not turn exactly 128 lines into 129.
    let trailing_newline_lines = format!(
        "{}\n",
        (0..128)
            .map(|index| format!("w{index}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let encoded_lines = url_encode(&trailing_newline_lines);
    let (status, _, body) = server
        .get(
            &token,
            &format!("/api/v1/media/recognize?title=Test&custom_words={encoded_lines}"),
        )
        .await;
    assert_eq!(status, 200, "128 lines with trailing newline body: {body}");

    server.stop().await;
}

fn url_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[tokio::test]
async fn tmdb_optional_pagination_contract() {
    let server = TestServer::start().await;
    let token = server.init_admin().await;
    server.configure_mocks(&token).await;

    // Both params omitted -> complete list, no pagination headers.
    let (status, headers, body) = server.get(&token, "/api/v1/tmdb/seasons/1396").await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"].as_array().expect("seasons").len(), 2);
    assert_eq!(header(&headers, "x-total-count"), None);

    let (status, headers, body) = server
        .get(&token, "/api/v1/tmdb/seasons/1396?page=2&count=1")
        .await;
    assert_eq!(status, 200, "body: {body}");
    let seasons = body["data"].as_array().expect("paged seasons");
    assert_eq!(seasons.len(), 1);
    assert_eq!(seasons[0]["season_number"], 2);
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-result-count"), Some("1"));
    assert_eq!(header(&headers, "x-page"), Some("2"));
    assert_eq!(header(&headers, "x-page-size"), Some("1"));

    // Only count present -> default page=1, still emits all headers.
    let (status, headers, body) = server
        .get(&token, "/api/v1/tmdb/seasons/1396?count=1")
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"].as_array().expect("seasons").len(), 1);
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-result-count"), Some("1"));
    assert_eq!(header(&headers, "x-page"), Some("1"));
    assert_eq!(header(&headers, "x-page-size"), Some("1"));

    // Episodes: full list without params, sliced with headers when requested.
    let (status, headers, body) = server.get(&token, "/api/v1/tmdb/1396/1").await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"].as_array().expect("episodes").len(), 2);
    assert_eq!(header(&headers, "x-total-count"), None);

    let (status, headers, body) = server
        .get(&token, "/api/v1/tmdb/1396/1?page=2&count=1")
        .await;
    assert_eq!(status, 200, "body: {body}");
    let episodes = body["data"].as_array().expect("paged episodes");
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0]["episode_number"], 2);
    assert_eq!(header(&headers, "x-total-count"), Some("2"));
    assert_eq!(header(&headers, "x-result-count"), Some("1"));
    assert_eq!(header(&headers, "x-page"), Some("2"));
    assert_eq!(header(&headers, "x-page-size"), Some("1"));

    for path in [
        "/api/v1/tmdb/seasons/1396?page=0",
        "/api/v1/tmdb/seasons/1396?count=0",
        "/api/v1/tmdb/seasons/1396?count=201",
        "/api/v1/tmdb/1396/1?page=0",
        "/api/v1/tmdb/1396/1?count=0",
        "/api/v1/tmdb/1396/1?count=201",
    ] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 422, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }

    // episode_group is part of the upstream query contract but not implemented in
    // Phase 2: non-empty values must fail loudly with 501 instead of being ignored.
    for path in [
        "/api/v1/tmdb/seasons/1396?episode_group=abc",
        "/api/v1/tmdb/1396/1?episode_group=abc",
        "/api/v1/tmdb/seasons/1396?episode_group=abc&page=0",
    ] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 501, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }
    // Empty/whitespace-only episode_group is treated as absent.
    let (status, _, body) = server
        .get(&token, "/api/v1/tmdb/seasons/1396?episode_group=")
        .await;
    assert_eq!(status, 200, "empty episode_group body: {body}");
    let (status, _, body) = server
        .get(&token, "/api/v1/tmdb/1396/1?episode_group=%20%20")
        .await;
    assert_eq!(status, 200, "whitespace episode_group body: {body}");

    server.stop().await;
}

#[tokio::test]
async fn error_semantics_douban_consistency_and_disabled_fallback() {
    let server = TestServer::start().await;
    let token = server.init_admin().await;
    server.configure_mocks(&token).await;

    // NotFound is 404 on both douban detail paths.
    for path in ["/api/v1/douban/404", "/api/v1/media/douban:404"] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 404, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }

    // Upstream 5xx is 502 on both douban detail paths.
    server
        .set_setting(
            &token,
            "DOUBAN_API_DOMAIN",
            json!(format!("http://{}/fail", server._douban.addr)),
        )
        .await;
    for path in ["/api/v1/douban/777", "/api/v1/media/douban:777"] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 502, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }

    // Explicit DOUBAN_ENABLED=false forces disabled even with TMDB configured.
    server
        .set_setting(
            &token,
            "TMDB_API_DOMAIN",
            json!(format!("http://{}/fail", server._tmdb.addr)),
        )
        .await;
    server
        .set_setting(&token, "DOUBAN_ENABLED", json!("false"))
        .await;
    server.reset_hits();
    let (status, _, body) = server
        .get(&token, "/api/v1/media/search?title=NoFallback&type=media")
        .await;
    assert_eq!(status, 502, "body: {body}");
    assert_eq!(
        server.douban_hits(),
        0,
        "disabled Douban must not be called"
    );
    assert_eq!(body["success"], false);

    for path in ["/api/v1/douban/888", "/api/v1/media/douban:888"] {
        let (status, _, body) = server.get(&token, path).await;
        assert_eq!(status, 503, "path {path} body: {body}");
        assert_eq!(body["success"], false);
    }
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=ExplicitDisabled&type=media&media_source=douban",
        )
        .await;
    assert_eq!(status, 503, "body: {body}");

    // Re-enable Douban and restore the mock; TMDB failure falls back again.
    server
        .set_setting(
            &token,
            "DOUBAN_API_DOMAIN",
            json!(format!("http://{}", server._douban.addr)),
        )
        .await;
    server
        .set_setting(&token, "DOUBAN_ENABLED", json!(true))
        .await;
    server.reset_hits();
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=FallbackAgain&type=media",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["source"], "douban");
    assert!(server.douban_hits() > 0);

    server.stop().await;
}

#[tokio::test]
async fn scraper_setting_validation_and_hot_reload() {
    let server = TestServer::start().await;
    let token = server.init_admin().await;

    // Invalid URL/type values are rejected before hitting the database.
    for (key, value) in [
        ("TMDB_API_DOMAIN", json!("http://user:pass@127.0.0.1:9")),
        ("TMDB_API_DOMAIN", json!("http://127.0.0.1:9?x=1")),
        ("DOUBAN_API_DOMAIN", json!("ftp://example.com")),
        ("DOUBAN_ENABLED", json!(123)),
        ("TMDB_API_KEY", json!(123)),
        ("TMDB_LANGUAGE", json!("bad language")),
    ] {
        let (status, body) = server.try_set_setting(&token, key, value).await;
        assert_eq!(status, 422, "setting {key} body: {body}");
        assert_eq!(body["success"], false);
    }
    let (_, _, stored) = server
        .get(&token, "/api/v1/system/setting/TMDB_API_DOMAIN")
        .await;
    assert!(
        stored["data"]["value"].is_null(),
        "invalid value must not persist"
    );

    // Valid settings apply immediately and reload the scraper config.
    server.configure_mocks(&token).await;
    let (status, _, body) = server
        .get(&token, "/api/v1/media/search?title=HotReload&type=media")
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["source"], "tmdb");

    // Concurrent writes to scraper settings are serialized and stay consistent.
    let (left, right) = tokio::join!(
        server.try_set_setting(&token, "TMDB_API_KEY", json!("test-key-a")),
        server.try_set_setting(&token, "TMDB_API_KEY", json!("test-key-b")),
    );
    assert_eq!(left.0, 200, "left body: {}", left.1);
    assert_eq!(right.0, 200, "right body: {}", right.1);
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/search?title=HotReloadAfterConcurrent&type=media",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"][0]["source"], "tmdb");

    // Clearing a setting with null is accepted.
    let (status, body) = server
        .try_set_setting(&token, "TMDB_API_DOMAIN", Value::Null)
        .await;
    assert_eq!(status, 200, "body: {body}");

    server.stop().await;
}

#[tokio::test]
async fn title_slash_titles_are_not_misclassified_as_paths() {
    let server = TestServer::start().await;
    let token = server.init_admin().await;

    for title in ["Face/Off", "Fate/stay night", "AC/DC"] {
        let encoded = url_encode(title);
        let (status, _, body) = server
            .get(&token, &format!("/api/v1/media/recognize?title={encoded}"))
            .await;
        assert_eq!(status, 200, "title {title} body: {body}");
        let meta = &body["data"]["meta_info"];
        let name = meta["name"].as_str().unwrap_or("").to_ascii_lowercase();
        let first = title
            .split('/')
            .next()
            .unwrap_or(title)
            .to_ascii_lowercase();
        let last = title
            .rsplit('/')
            .next()
            .unwrap_or(title)
            .to_ascii_lowercase();
        assert!(
            name.starts_with(&first) && name != last,
            "title {title} was parsed as a path: {meta}"
        );
        assert!(body["data"]["media_info"].is_null());
    }

    let path = url_encode("/tv/Show (2024)/Season 1/Show.S01E01.1080p.mkv");
    let (status, _, body) = server
        .get(&token, &format!("/api/v1/media/recognize?title={path}"))
        .await;
    assert_eq!(status, 200, "path body: {body}");
    assert_eq!(body["data"]["meta_info"]["year"], "2024");
    assert_eq!(body["data"]["meta_info"]["season"], "S01");
    assert_eq!(body["data"]["meta_info"]["episode"], "E01");

    let url = url_encode("https://example.com/video.mkv");
    let (status, _, body) = server
        .get(&token, &format!("/api/v1/media/recognize?title={url}"))
        .await;
    assert_eq!(status, 200, "url body: {body}");
    assert_eq!(body["success"], true);

    server.stop().await;
}
