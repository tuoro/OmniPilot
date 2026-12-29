//! Phase 2 识别/刮削 REST API 端到端集成测试（真实 TCP + 本地 Mock TMDB/豆瓣）。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::Path as AxumPath;
use axum::http::StatusCode;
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

fn tmdb_router() -> Router {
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
}

async fn tmdb_search_multi() -> Json<Value> {
    Json(json!({
        "page": 1, "total_pages": 1, "total_results": 2,
        "results": [tmdb_movie_value(), tmdb_tv_value()]
    }))
}

async fn tmdb_search_movie() -> Json<Value> {
    Json(json!({
        "page": 1, "total_pages": 1, "total_results": 1,
        "results": [tmdb_movie_value()]
    }))
}

async fn tmdb_search_tv() -> Json<Value> {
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

async fn tmdb_movie(AxumPath(id): AxumPath<String>) -> Json<Value> {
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

async fn tmdb_tv(AxumPath(id): AxumPath<String>) -> Json<Value> {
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

async fn tmdb_season(AxumPath((id, season)): AxumPath<(String, u32)>) -> Json<Value> {
    Json(json!({
        "id": 3577, "air_date": "2008-01-20", "name": "Season 1",
        "overview": "First season", "poster_path": "/s1.jpg",
        "season_number": season, "vote_average": 8.9,
        "episodes": [{
            "id": 62085, "air_date": "2008-01-20", "episode_number": 1,
            "episode_type": "standard", "name": format!("Pilot {id}-{season}"),
            "overview": "Walter White starts cooking.", "runtime": 58,
            "season_number": season, "still_path": "/e1.jpg", "vote_average": 8.2
        }]
    }))
}

fn douban_router() -> Router {
    Router::new()
        .route("/search/movie", get(douban_search))
        .route("/movie/{id}", get(douban_detail))
        .route("/tv/{id}", get(douban_tv_detail))
}

async fn douban_search() -> Json<Value> {
    Json(json!({
        "total": 1, "count": 1, "start": 0,
        "subjects": [douban_value("1292052", "肖申克的救赎", "The Shawshank Redemption")]
    }))
}

async fn douban_detail(AxumPath(id): AxumPath<String>) -> Json<Value> {
    Json(douban_value(
        &id,
        "肖申克的救赎",
        "The Shawshank Redemption",
    ))
}

async fn douban_tv_detail(AxumPath(id): AxumPath<String>) -> Json<Value> {
    Json(douban_value(&id, "绝命毒师", "Breaking Bad"))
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
    client: reqwest::Client,
}

impl TestServer {
    async fn start() -> Self {
        let tmdb = spawn_mock(tmdb_router()).await;
        let douban = spawn_mock(douban_router()).await;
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

    async fn set_setting(&self, token: &str, key: &str, value: Value) {
        let response = self
            .client
            .post(format!("{}/api/v1/system/setting/{key}", self.base))
            .bearer_auth(token)
            .json(&value)
            .send()
            .await
            .expect("setting request");
        assert_eq!(
            response.status().as_u16(),
            200,
            "setting {key} failed: {:?}",
            response.text().await
        );
    }

    async fn get(&self, token: &str, path: &str) -> (u16, reqwest::header::HeaderMap, Value) {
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
}

#[tokio::test]
async fn media_recognize_and_scrape_end_to_end() {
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

    // No external key configured: local recognition still returns 200 and media_info null.
    let (status, _, body) = server
        .get(
            &token,
            "/api/v1/media/recognize?title=Breaking.Bad.S01E01.2008.1080p.WEB-DL.H264.AAC",
        )
        .await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["success"], true);
    assert!(body["data"]["meta_info"].is_object());
    assert!(body["data"]["meta_info"]["name"].is_string());
    assert_eq!(body["data"]["meta_info"]["season"], "S01");
    assert_eq!(body["data"]["meta_info"]["episode"], "E01");
    assert_eq!(body["data"]["meta_info"]["resource_pix"], "1080p");
    assert!(body["data"]["media_info"].is_null());

    // Configure both providers through systemconfig; hot reload should pick them up.
    server
        .set_setting(&token, "TMDB_API_KEY", json!("test-key"))
        .await;
    server
        .set_setting(
            &token,
            "TMDB_API_DOMAIN",
            json!(format!("http://{}", server._tmdb.addr)),
        )
        .await;
    server
        .set_setting(
            &token,
            "DOUBAN_API_DOMAIN",
            json!(format!("http://{}", server._douban.addr)),
        )
        .await;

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
    assert_eq!(
        headers
            .get("x-total-count")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        headers
            .get("x-result-count")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        headers.get("x-page").and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        headers
            .get("x-page-size")
            .and_then(|value| value.to_str().ok()),
        Some("8")
    );

    // TMDB detail and season endpoints.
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

    let (status, _, body) = server.get(&token, "/api/v1/tmdb/seasons/1396").await;
    assert_eq!(status, 200, "body: {body}");
    let seasons = body["data"].as_array().expect("seasons array");
    assert_eq!(seasons.len(), 2);
    assert_eq!(seasons[0]["season_number"], 1);
    assert_eq!(seasons[1]["name"], "Season 2");

    let (status, _, body) = server.get(&token, "/api/v1/tmdb/1396/1").await;
    assert_eq!(status, 200, "body: {body}");
    let episodes = body["data"].as_array().expect("episodes array");
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0]["episode_number"], 1);
    assert_eq_string_prefix(&episodes[0]["name"], "Pilot 1396-1");

    // Douban detail endpoint.
    let (status, _, body) = server.get(&token, "/api/v1/douban/1292052").await;
    assert_eq!(status, 200, "body: {body}");
    assert_eq!(body["data"]["title"], "肖申克的救赎");
    assert_eq!(body["data"]["source"], "douban");
    assert_eq!(body["data"]["douban_id"], "1292052");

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

fn assert_eq_string_prefix(value: &Value, prefix: &str) {
    let text = value.as_str().expect("string value");
    assert!(
        text.starts_with(prefix),
        "expected {prefix:?} prefix, got {text:?}"
    );
}
