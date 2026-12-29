//! Route A SSE 流式搜索与登录限流集成测试。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::routing::get;
use axum::{Json, Router as AxumRouter};
use common::{Auth, TestApp, spawn_router};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[derive(Clone, Default)]
struct MockState {
    slow_active: Arc<AtomicUsize>,
    last_page: Arc<std::sync::Mutex<Option<String>>>,
}

fn mock_torrent(title: &str, id: u64) -> Value {
    json!({
        "attributes": {
            "name": title,
            "description": "Mock stream release",
            "download_link": format!("/dl/{id}.torrent"),
            "details_link": format!("/details/{id}"),
            "size": 1_500_000_000u64,
            "seeders": 12,
            "leechers": 1,
            "completed": 3,
            "created_at": "2024-06-01 12:00:00",
        }
    })
}

fn site_router(mock: MockState) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { "<html><body>stream mock</body></html>" }),
        )
        .route("/api/torrents", get(mock_torrents))
        .route("/api/slow", get(mock_slow))
        .with_state(mock)
}

async fn mock_torrents(
    State(mock): State<MockState>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    *mock.last_page.lock().expect("page lock") = query.get("page").cloned();
    Json(json!({
        "data": [
            mock_torrent("Fight Club 1999 1080p BluRay x264", 1),
            mock_torrent("Fight Club 1999 2160p WEB-DL HDR", 2),
        ]
    }))
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn mock_slow(State(mock): State<MockState>) -> Json<Value> {
    mock.slow_active.fetch_add(1, Ordering::SeqCst);
    let _guard = ActiveGuard(Arc::clone(&mock.slow_active));
    tokio::time::sleep(Duration::from_secs(60)).await;
    Json(json!({"data": []}))
}

fn tmdb_router() -> Router {
    AxumRouter::new().route(
        "/movie/550",
        get(|| async {
            Json(json!({
                "id": 550,
                "title": "Fight Club",
                "original_title": "Fight Club",
                "release_date": "1999-10-15",
                "poster_path": "/p.jpg",
                "vote_average": 8.4,
                "genres": [{"id": 18, "name": "Drama"}]
            }))
        }),
    )
}

async fn mock_counted_tmdb_movie(State(hits): State<Arc<AtomicUsize>>) -> Json<Value> {
    hits.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "id": 550,
        "title": "Fight Club",
        "original_title": "Fight Club",
        "release_date": "1999-10-15",
        "poster_path": "/p.jpg",
        "vote_average": 8.4,
        "genres": [{"id": 18, "name": "Drama"}]
    }))
}

fn counted_tmdb_router(hits: Arc<AtomicUsize>) -> Router {
    AxumRouter::new()
        .route("/movie/550", get(mock_counted_tmdb_movie))
        .with_state(hits)
}

async fn create_site(
    app: &TestApp,
    session: &common::Session,
    site_addr: std::net::SocketAddr,
    name: &str,
    domain: &str,
    search_path: &str,
) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&session.access_token),
            Some(&json!({
                "name": name,
                "domain": domain,
                "url": format!("http://{site_addr}/"),
                "timeout": 5,
                "note": {"schema": "json", "search_path": search_path},
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("site id")
}

async fn put_setting(app: &TestApp, session: &common::Session, key: &str, value: Value) {
    let response = app
        .request(
            Method::PUT,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(&session.access_token),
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

fn parse_sse(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(|data| {
            serde_json::from_str(data).unwrap_or_else(|error| {
                panic!("invalid SSE JSON {data}: {error}");
            })
        })
        .collect()
}

async fn collect_sse(body: Body) -> (String, Vec<Value>) {
    let mut stream = body.into_data_stream();
    let mut text = String::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            Ok(Some(Err(error))) => panic!("SSE body error: {error}"),
            Ok(None) => break,
            Err(_) => panic!("SSE body timed out; partial={text}"),
        }
    }
    let events = parse_sse(&text);
    (text, events)
}

async fn wait_until(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        if Instant::now() >= deadline {
            panic!("timed out waiting for {label}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn sse_requires_resource_cookie_and_emits_ordered_events() {
    let mock = MockState::default();
    let site_addr = spawn_router(site_router(mock.clone())).await;
    let app = TestApp::new("sse-flow").await;
    let (admin, _) = app.bootstrap_admin("sse-flow").await;
    create_site(
        &app,
        &admin,
        site_addr,
        "MockStream",
        "mock-stream.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;

    let path = "/api/v1/search/title/stream?keyword=Fight&source_page=2&media_type=电影";
    let bearer_only = app
        .app
        .clone()
        .oneshot(app.build_request(Method::GET, path, Auth::Bearer(&admin.access_token), None))
        .await
        .expect("router responds");
    assert_eq!(bearer_only.status(), StatusCode::UNAUTHORIZED);

    let query_token = app
        .app
        .clone()
        .oneshot(app.build_request(
            Method::GET,
            &format!("{path}&token={}", admin.access_token),
            Auth::None,
            None,
        ))
        .await
        .expect("router responds");
    assert_eq!(query_token.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .app
        .clone()
        .oneshot(app.build_request(Method::GET, path, Auth::Cookie(&admin.cookie), None))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/event-stream"),
        "content-type: {content_type}"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );

    let (text, events) = collect_sse(response.into_body()).await;
    assert!(
        !text.contains("event:"),
        "Route A uses data-only SSE events: {text}"
    );
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(types, vec!["start", "site", "result", "done"]);
    assert_eq!(events[0]["total_sites"], 1);
    assert_eq!(events[1]["page"]["site_name"], "MockStream");
    assert_eq!(events[1]["page"]["site_page"], 1);
    assert_eq!(events[2]["site"]["site_page"], 1);
    assert_eq!(events[2]["results"].as_array().expect("results").len(), 2);
    assert_eq!(events[3]["results"].as_array().expect("results").len(), 2);
    assert_eq!(
        mock.last_page.lock().expect("page lock").as_deref(),
        Some("2")
    );

    let result = &events[2]["results"][0];
    assert!(result["score_breakdown"]["total"].is_number());
    assert!(result.get("score").is_none());
    let torrent = &result["torrent_info"];
    assert_eq!(torrent["site_priority"], 1);
    assert!(torrent.get("upload_factor").is_some());
    assert!(torrent.get("download_factor").is_some());
    assert_eq!(torrent["category"], "movie");
    for removed in [
        "date_elapsed",
        "freedate",
        "pri_order",
        "site_order",
        "volume_factor",
    ] {
        assert!(
            torrent.get(removed).is_none(),
            "removed field {removed} leaked"
        );
    }

    let bad_query = app
        .request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight&mtype=movie",
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(bad_query.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad_query.json()["code"], "validation_error");
}

#[tokio::test]
async fn media_sse_requires_cookie_and_streams_target_results() {
    let mock = MockState::default();
    let site_addr = spawn_router(site_router(mock.clone())).await;
    let tmdb_addr = spawn_router(tmdb_router()).await;
    let app = TestApp::new("sse-media").await;
    let (admin, _) = app.bootstrap_admin("sse-media").await;
    put_setting(&app, &admin, "tmdb.api_key", json!("tmdb-test-key")).await;
    put_setting(
        &app,
        &admin,
        "tmdb.base_url",
        json!(format!("http://{tmdb_addr}")),
    )
    .await;
    put_setting(&app, &admin, "douban.enabled", json!(false)).await;
    create_site(
        &app,
        &admin,
        site_addr,
        "MockMediaStream",
        "mock-media-stream.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;

    let path = "/api/v1/search/media/tmdb/550/stream?media_type=movie&source_page=2";
    let bearer_only = app
        .app
        .clone()
        .oneshot(app.build_request(Method::GET, path, Auth::Bearer(&admin.access_token), None))
        .await
        .expect("router responds");
    assert_eq!(bearer_only.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .app
        .clone()
        .oneshot(app.build_request(Method::GET, path, Auth::Cookie(&admin.cookie), None))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let (_text, events) = collect_sse(response.into_body()).await;
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(types, vec!["start", "site", "result", "done"]);
    assert_eq!(events[1]["page"]["site_page"], 1);
    assert_eq!(
        mock.last_page.lock().expect("page lock").as_deref(),
        Some("2")
    );
    let results = events[3]["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    for result in results {
        assert_eq!(result["media_info"]["type"], "movie");
        assert_eq!(result["media_info"]["title"], "Fight Club");
        assert_eq!(result["media_info_is_target"], true);
        assert_eq!(result["torrent_info"]["category"], "movie");
    }
}

#[tokio::test]
async fn sse_concurrency_cap_is_429_and_disconnect_releases_permit() {
    let mock = MockState::default();
    let site_addr = spawn_router(site_router(mock.clone())).await;
    let app = TestApp::new("sse-cap").await;
    let (admin, _) = app.bootstrap_admin("sse-cap").await;
    create_site(
        &app,
        &admin,
        site_addr,
        "MockSlow",
        "mock-slow.example",
        "/api/slow?search={keyword}&page={page}",
    )
    .await;
    app.state
        .sse_absolute_timeout_ms
        .store(60_000, Ordering::SeqCst);

    let mut held = Vec::new();
    while let Ok(permit) = app.state.sse_semaphore.clone().try_acquire_owned() {
        held.push(permit);
    }
    assert_eq!(held.len(), 16);
    let limited = app
        .request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        limited
            .headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let body = limited.json();
    assert_eq!(body["code"], "rate_limited");
    assert!(body["message"].is_string());
    drop(held);
    assert_eq!(app.state.sse_semaphore.available_permits(), 16);

    let response = app
        .app
        .clone()
        .oneshot(app.build_request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&admin.cookie),
            None,
        ))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.state.sse_semaphore.available_permits(), 15);
    drop(response);
    wait_until("SSE permit release after disconnect", || {
        app.state.sse_semaphore.available_permits() == 16
    })
    .await;
    wait_until("slow upstream cancellation after disconnect", || {
        mock.slow_active.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn sse_deadline_emits_timeout_terminal_and_releases_resources() {
    let mock = MockState::default();
    let site_addr = spawn_router(site_router(mock.clone())).await;
    let app = TestApp::new("sse-timeout").await;
    let (admin, _) = app.bootstrap_admin("sse-timeout").await;
    create_site(
        &app,
        &admin,
        site_addr,
        "MockSlow",
        "mock-slow-timeout.example",
        "/api/slow?search={keyword}&page={page}",
    )
    .await;
    app.state
        .sse_absolute_timeout_ms
        .store(150, Ordering::SeqCst);

    let response = app
        .app
        .clone()
        .oneshot(app.build_request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&admin.cookie),
            None,
        ))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let (_text, events) = collect_sse(response.into_body()).await;
    assert_eq!(
        events.first().map(|e| e["type"].clone()),
        Some(json!("start"))
    );
    let terminal = events.last().expect("terminal event");
    assert_eq!(terminal["type"], "error");
    assert_eq!(terminal["code"], "stream_timeout");
    assert!(events.len() <= 3, "unexpected events: {events:?}");
    wait_until("SSE permit release after timeout", || {
        app.state.sse_semaphore.available_permits() == 16
    })
    .await;
    wait_until("slow upstream cancellation after timeout", || {
        mock.slow_active.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn sse_full_channel_still_delivers_reserved_timeout_terminal() {
    let mock = MockState::default();
    let site_addr = spawn_router(site_router(mock.clone())).await;
    let app = TestApp::new("sse-full").await;
    let (admin, _) = app.bootstrap_admin("sse-full").await;
    for index in 0..10 {
        create_site(
            &app,
            &admin,
            site_addr,
            &format!("MockFast{index}"),
            &format!("mock-fast-{index}.example"),
            "/api/torrents?search={keyword}&page={page}",
        )
        .await;
    }
    app.state
        .sse_absolute_timeout_ms
        .store(150, Ordering::SeqCst);

    let response = app
        .app
        .clone()
        .oneshot(app.build_request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&admin.cookie),
            None,
        ))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    // Deliberately do not poll the body: the bounded channel fills up, then
    // the absolute deadline must still enqueue the terminal timeout event.
    tokio::time::sleep(Duration::from_millis(450)).await;
    let (_text, events) = collect_sse(response.into_body()).await;
    let terminal = events.last().expect("terminal event");
    assert_eq!(terminal["type"], "error");
    assert_eq!(terminal["code"], "stream_timeout");
    assert!(!events.iter().any(|event| event["type"] == "done"));
    assert!(
        events.len() <= 8,
        "bounded channel must cap queued events: {}",
        events.len()
    );
    wait_until("SSE permit release after full-channel timeout", || {
        app.state.sse_semaphore.available_permits() == 16
    })
    .await;
}

#[tokio::test]
async fn login_failures_lock_out_with_429_and_retry_after() {
    let app = TestApp::new("login-throttle").await;
    let _ = app.bootstrap_admin("login-throttle").await;
    for attempt in 0..5 {
        let response = app
            .request(
                Method::POST,
                "/api/v1/auth/login",
                Auth::None,
                Some(&json!({"username": "admin", "password": "wrong-password"})),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }
    let locked = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": "AdminPass123!"})),
        )
        .await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(locked.json()["code"], "rate_limited");
    let retry_after = locked
        .headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("numeric retry-after");
    assert!(retry_after >= 30, "retry-after: {retry_after}");
}

#[tokio::test]
async fn saturated_sse_media_stream_is_429_without_tmdb_requests() {
    let hits = Arc::new(AtomicUsize::new(0));
    let tmdb_addr = spawn_router(counted_tmdb_router(Arc::clone(&hits))).await;
    let app = TestApp::new("sse-media-cap").await;
    let (admin, _) = app.bootstrap_admin("sse-media-cap").await;
    put_setting(&app, &admin, "tmdb.api_key", json!("tmdb-test-key")).await;
    put_setting(
        &app,
        &admin,
        "tmdb.base_url",
        json!(format!("http://{tmdb_addr}")),
    )
    .await;
    put_setting(&app, &admin, "douban.enabled", json!(false)).await;

    let mut held = Vec::new();
    while let Ok(permit) = app.state.sse_semaphore.clone().try_acquire_owned() {
        held.push(permit);
    }
    assert_eq!(held.len(), 16);
    let limited = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb/550/stream?media_type=movie",
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(
        limited.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        limited.text()
    );
    assert_eq!(
        limited
            .headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(limited.json()["code"], "rate_limited");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "saturated stream must return 429 before touching TMDB"
    );
    assert_eq!(app.state.sse_semaphore.available_permits(), 0);
    drop(held);
    assert_eq!(app.state.sse_semaphore.available_permits(), 16);
}

#[tokio::test]
async fn sse_per_user_quota_limits_one_user_without_blocking_others() {
    let mock = MockState::default();
    let site_addr = spawn_router(site_router(mock.clone())).await;
    let app = TestApp::new("sse-user-quota").await;
    let (admin, _) = app.bootstrap_admin("sse-user-quota").await;
    create_site(
        &app,
        &admin,
        site_addr,
        "MockSlowQuota",
        "mock-slow-quota.example",
        "/api/slow?search={keyword}&page={page}",
    )
    .await;
    app.state
        .sse_absolute_timeout_ms
        .store(5_000, Ordering::SeqCst);

    let created = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "normal-user",
                "password": "UserPass123!"
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let normal = app.login("normal-user", "UserPass123!").await;

    let mut held = Vec::new();
    for _ in 0..4 {
        let response = app
            .app
            .clone()
            .oneshot(app.build_request(
                Method::GET,
                "/api/v1/search/title/stream?keyword=Fight",
                Auth::Cookie(&normal.cookie),
                None,
            ))
            .await
            .expect("router responds");
        assert_eq!(response.status(), StatusCode::OK);
        held.push(response);
    }
    let limited = app
        .request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&normal.cookie),
            None,
        )
        .await;
    assert_eq!(
        limited.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        limited.text()
    );
    assert_eq!(limited.json()["code"], "rate_limited");

    let other = app
        .app
        .clone()
        .oneshot(app.build_request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&admin.cookie),
            None,
        ))
        .await
        .expect("router responds");
    assert_eq!(
        other.status(),
        StatusCode::OK,
        "another user must still be able to stream"
    );
    drop(other);
    drop(held);
    wait_until("per-user sse slots release", || {
        app.state.sse_semaphore.available_permits() == 16
    })
    .await;
    let again = app
        .app
        .clone()
        .oneshot(app.build_request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight",
            Auth::Cookie(&normal.cookie),
            None,
        ))
        .await
        .expect("router responds");
    assert_eq!(again.status(), StatusCode::OK);
    drop(again);
    wait_until("sse slots release after cleanup", || {
        app.state.sse_semaphore.available_permits() == 16
    })
    .await;
}
