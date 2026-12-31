//! 媒体识别/刮削、搜索、种子缓存、CookieCloud 与 SSE 的集成测试。

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{Method, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use common::{Auth, TestApp, spawn_router};
use omni_clients::{derive_cookiecloud_key, encrypt_cookiecloud};
use serde_json::{Value, json};

const CC_KEY: &str = "{{SECRET_b5t3spna}}";
const CC_PASSWORD: &str = "{{SECRET_2uwr7chk}}";
const CC_COOKIE: &str = "session=cc-synced-cookie";

fn movie_550() -> Value {
    json!({
        "id": 550,
        "title": "Fight Club",
        "original_title": "Fight Club",
        "release_date": "1999-10-15",
        "overview": "A ticking-time-bomb insomniac and a slippery soap salesman...",
        "poster_path": "/pB8BM7pdSp6B6Ih7ZtZvILe6w7q.jpg",
        "backdrop_path": "/hZkgoQYus5vegHoetLkCJzb17zJ.jpg",
        "vote_average": 8.433,
        "runtime": 139,
        "status": "Released",
        "tagline": "Mischief. Mayhem. Soap.",
        "genres": [{"id": 18, "name": "Drama"}],
        "imdb_id": "tt0137523"
    })
}

fn tv_1396() -> Value {
    json!({
        "id": 1396,
        "name": "Breaking Bad",
        "original_name": "Breaking Bad",
        "first_air_date": "2008-01-20",
        "overview": "Walter White, a chemistry teacher...",
        "poster_path": "/ggFHVNu6YYI5L9pCfOacjizRGt.jpg",
        "backdrop_path": "/tsRy63Mu5cu8etL1X7ZLyf7UP1M.jpg",
        "vote_average": 8.9,
        "number_of_seasons": 1,
        "number_of_episodes": 2,
        "status": "Ended",
        "tagline": "Remember my name.",
        "genres": [{"id": 18, "name": "Drama"}],
        "seasons": [{
            "id": 1,
            "season_number": 1,
            "name": "Season 1",
            "overview": "First season",
            "poster_path": "/season1.jpg",
            "air_date": "2008-01-20",
            "episode_count": 2,
            "vote_average": 8.8
        }]
    })
}

fn tmdb_router() -> Router {
    Router::new()
        .route("/movie/{id}", get(mock_tmdb_movie))
        .route("/tv/{id}", get(mock_tmdb_tv))
        .route("/tv/{id}/season/{season}", get(mock_tmdb_season))
        .route("/search/movie", get(mock_tmdb_search_movie))
        .route("/search/tv", get(mock_tmdb_search_tv))
        .route("/search/multi", get(mock_tmdb_search_movie))
}

async fn mock_tmdb_movie(AxumPath(id): AxumPath<String>) -> Json<Value> {
    if id == "550" {
        Json(movie_550())
    } else {
        Json(
            json!({"id": id.parse::<u64>().unwrap_or(1), "title": "Fight Club", "release_date": "1999-10-15"}),
        )
    }
}

async fn mock_tmdb_tv(AxumPath(id): AxumPath<String>) -> Json<Value> {
    if id == "1396" {
        Json(tv_1396())
    } else {
        Json(
            json!({"id": id.parse::<u64>().unwrap_or(1), "name": "Breaking Bad", "first_air_date": "2008-01-20"}),
        )
    }
}

async fn mock_tmdb_season(AxumPath((_id, season)): AxumPath<(String, String)>) -> Json<Value> {
    Json(json!({
        "id": 1,
        "season_number": season.parse::<u32>().unwrap_or(1),
        "name": "Season 1",
        "overview": "First season",
        "poster_path": "/season1.jpg",
        "air_date": "2008-01-20",
        "episodes": [{
            "id": 1,
            "episode_number": 1,
            "name": "Pilot",
            "overview": "Pilot episode",
            "air_date": "2008-01-20",
            "runtime": 58,
            "still_path": "/pilot.jpg",
            "vote_average": 8.5,
            "episode_type": "standard",
            "season_number": 1
        }]
    }))
}

async fn mock_tmdb_search_movie() -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 550,
            "media_type": "movie",
            "title": "Fight Club",
            "original_title": "Fight Club",
            "release_date": "1999-10-15",
            "overview": "A ticking-time-bomb insomniac...",
            "poster_path": "/pB8BM7pdSp6B6Ih7ZtZvILe6w7q.jpg",
            "backdrop_path": "/hZkgoQYus5vegHoetLkCJzb17zJ.jpg",
            "vote_average": 8.4
        }]
    }))
}

async fn mock_tmdb_search_tv() -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 1396,
            "media_type": "tv",
            "name": "Breaking Bad",
            "original_name": "Breaking Bad",
            "first_air_date": "2008-01-20",
            "overview": "Walter White...",
            "poster_path": "/ggFHVNu6YYI5L9pCfOacjizRGt.jpg",
            "backdrop_path": "/tsRy63Mu5cu8etL1X7ZLyf7UP1M.jpg",
            "vote_average": 8.9
        }]
    }))
}

async fn mock_paged_site(
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let page = query
        .get("page")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let data: Vec<Value> = if page == 1 {
        (1u64..=60)
            .map(|index| {
                mock_torrent_item(&format!("Fight Club 1999 1080p WEB-DL X{index:02}"), index)
            })
            .collect()
    } else {
        (1u64..=20)
            .map(|index| {
                mock_torrent_item(
                    &format!("Fight Club 1999 1080p WEB-DL Y{index:02}"),
                    1_000 + index,
                )
            })
            .collect()
    };
    Json(json!({"data": data}))
}

fn paged_site_router() -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { "<html><body>paged tracker home</body></html>" }),
        )
        .route("/api/torrents", get(mock_paged_site))
}

fn mock_torrent_item(title: &str, id: u64) -> Value {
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

#[derive(Clone)]
struct SiteMock {
    slow_active: Arc<AtomicUsize>,
}

fn mock_site_router(mock: SiteMock) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { "<html><body>mock tracker home</body></html>" }),
        )
        .route(
            "/api/torrents",
            get(|State(_mock): State<SiteMock>| async move {
                Json(json!({
                    "data": [
                        mock_torrent_item("Fight Club 1999 1080p BluRay x264", 1),
                        mock_torrent_item("Fight Club 1999 2160p WEB-DL HDR", 2),
                    ]
                }))
            }),
        )
        .route("/api/slow", get(mock_site_slow))
        .with_state(mock)
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn mock_site_slow(State(mock): State<SiteMock>) -> Json<Value> {
    mock.slow_active.fetch_add(1, Ordering::SeqCst);
    let _guard = ActiveGuard(Arc::clone(&mock.slow_active));
    tokio::time::sleep(Duration::from_secs(60)).await;
    Json(json!({"data": []}))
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

async fn configure_tmdb(app: &TestApp, session: &common::Session, tmdb_addr: std::net::SocketAddr) {
    put_setting(app, session, "tmdb.api_key", json!("tmdb-test-key")).await;
    put_setting(
        app,
        session,
        "tmdb.base_url",
        json!(format!("http://{tmdb_addr}")),
    )
    .await;
    put_setting(app, session, "douban.enabled", json!(false)).await;
}

#[tokio::test]
async fn media_recognize_search_detail_and_tmdb_seasons() {
    let tmdb_addr = spawn_router(tmdb_router()).await;
    let app = TestApp::new("media").await;
    let (admin, _) = app.bootstrap_admin("media").await;
    configure_tmdb(&app, &admin, tmdb_addr).await;

    let movie = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/550",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(movie.status, StatusCode::OK, "{}", movie.text());
    let body = movie.json();
    assert_eq!(body["type"], "movie");
    assert_eq!(body["title"], "Fight Club");
    assert_eq!(body["original_title"], "Fight Club");
    for removed in ["en_title", "media_source", "media_id"] {
        assert!(
            body.get(removed).is_none(),
            "removed field {removed} leaked"
        );
    }

    let tv = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/1396?media_type=tv",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tv.status, StatusCode::OK, "{}", tv.text());
    let tv_body = tv.json();
    assert_eq!(tv_body["type"], "tv");
    assert_eq!(tv_body["title"], "Breaking Bad");

    let seasons = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/1396/seasons",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(seasons.status, StatusCode::OK, "{}", seasons.text());
    let body = seasons.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 20);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["season_number"], 1);

    let season = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/1396/seasons/1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(season.status, StatusCode::OK, "{}", season.text());
    let body = season.json();
    assert_eq!(body["season_number"], 1);
    assert_eq!(body["episode_count"], 1);
    assert_eq!(body["episodes"].as_array().expect("episodes").len(), 1);
    assert_eq!(body["episodes"][0]["episode_number"], 1);

    let unused_param = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/550?title=ignored&year=1999",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(unused_param.status, StatusCode::UNPROCESSABLE_ENTITY);

    let search = app
        .request(
            Method::GET,
            "/api/v1/media/search?title=Fight%20Club&media_type=movie",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(search.status, StatusCode::OK, "{}", search.text());
    let body = search.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 20);
    assert!(body["total"].as_u64().expect("total") >= 1);
    assert_eq!(body["items"][0]["type"], "movie");
    assert_eq!(body["items"][0]["title"], "Fight Club");

    let tv_search = app
        .request(
            Method::GET,
            "/api/v1/media/search?title=Breaking%20Bad&media_type=电视剧",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tv_search.status, StatusCode::OK);
    let body = tv_search.json();
    assert!(
        body["items"]
            .as_array()
            .expect("items")
            .iter()
            .any(|item| item["type"] == "tv")
    );

    let recognize = app
        .request(
            Method::GET,
            "/api/v1/media/recognize?title=Fight.Club.1999.1080p.BluRay",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(recognize.status, StatusCode::OK, "{}", recognize.text());
    let body = recognize.json();
    assert_eq!(body["meta_info"]["type"], "movie");
    assert_eq!(body["meta_info"]["name"], "Fight Club");
    assert_eq!(body["media_info"]["type"], "movie");

    let recognize_path = app
        .request(
            Method::GET,
            "/api/v1/media/recognize-path?path=/downloads/Fight.Club.1999.1080p.BluRay.mkv",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        recognize_path.status,
        StatusCode::OK,
        "{}",
        recognize_path.text()
    );
    assert_eq!(recognize_path.json()["meta_info"]["type"], "movie");

    let unsupported = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/550?media_type=music",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert!(matches!(
        unsupported.status,
        StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST
    ));

    let douban = app
        .request(
            Method::GET,
            "/api/v1/media/douban/123",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(douban.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(douban.json()["code"], "provider_unavailable");
}

#[tokio::test]
async fn title_search_last_context_and_torrent_cache_contract() {
    let mock = SiteMock {
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock)).await;
    let app = TestApp::new("search-title").await;
    let (admin, _) = app.bootstrap_admin("search-title").await;
    let domain = "mock-search.example";
    create_site(
        &app,
        &admin,
        site_addr,
        "MockSearch",
        domain,
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;

    let search = app
        .request(
            Method::GET,
            "/api/v1/search/title?keyword=Fight%20Club&media_type=电影&page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(search.status, StatusCode::OK, "{}", search.text());
    let body = search.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 1);
    assert_eq!(body["total"], 2);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    let item = &items[0];
    let torrent = &item["torrent_info"];
    assert_eq!(torrent["site_priority"], 1);
    assert!(torrent.get("upload_factor").is_some());
    assert!(torrent.get("download_factor").is_some());
    assert_eq!(torrent["category"], "movie");
    assert!(item["score_breakdown"]["total"].is_number());
    assert!(item.get("score").is_none());
    for removed in [
        "date_elapsed",
        "freedate",
        "freedate_diff",
        "pri_order",
        "site_order",
        "volume_factor",
        "site_proxy",
        "site_downloader",
    ] {
        assert!(
            torrent.get(removed).is_none(),
            "removed field {removed} leaked"
        );
    }

    for path in [
        "/api/v1/search/title?keyword=Fight&mtype=movie",
        "/api/v1/search/title?keyword=Fight&manual_paging=yes",
        "/api/v1/search/title?keyword=Fight&source=site",
        "/api/v1/search/title?keyword=Fight&music_type=album",
    ] {
        let response = app
            .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    }

    let last = app
        .request(
            Method::GET,
            "/api/v1/search/last?page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(last.status, StatusCode::OK, "{}", last.text());
    let body = last.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 1);
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);

    let context = app
        .request(
            Method::GET,
            "/api/v1/search/last/context",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(context.status, StatusCode::OK, "{}", context.text());
    let body = context.json();
    assert!(body["params"].is_object());
    assert!(body["results"].is_array());
    assert!(body["diagnostics"].is_object());

    let cache = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache?page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(cache.status, StatusCode::OK, "{}", cache.text());
    let body = cache.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 1);
    assert_eq!(body["total"], 2);
    let items = body["items"].as_array().expect("cache items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["domain"], domain);
    assert!(
        items[0]["title"]
            .as_str()
            .expect("title")
            .starts_with("Fight Club 1999")
    );
    let hash = items[0]["hash"].as_str().expect("hash").to_owned();

    let brief = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache?brief=true",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(brief.status, StatusCode::OK);
    assert_eq!(brief.json()["total"], 2);

    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/torrents/cache/{domain}/{hash}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let deleted_again = app
        .request(
            Method::DELETE,
            &format!("/api/v1/torrents/cache/{domain}/{hash}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted_again.status, StatusCode::NOT_FOUND);

    let cleared = app
        .request(
            Method::DELETE,
            "/api/v1/torrents/cache",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(cleared.status, StatusCode::NO_CONTENT);
    let empty = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(empty["total"], 0);
    assert_eq!(empty["items"], json!([]));

    let normal = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "search-viewer", "password": "user-pass-12345678"})),
        )
        .await;
    assert_eq!(normal.status, StatusCode::CREATED);
    let viewer = app.login("search-viewer", "user-pass-12345678").await;
    let forbidden = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache",
            Auth::Bearer(&viewer.access_token),
            None,
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn media_search_stream_and_reidentify() {
    let mock = SiteMock {
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock)).await;
    let tmdb_addr = spawn_router(tmdb_router()).await;
    let app = TestApp::new("search-media").await;
    let (admin, _) = app.bootstrap_admin("search-media").await;
    configure_tmdb(&app, &admin, tmdb_addr).await;
    let domain = "mock-media.example";
    create_site(
        &app,
        &admin,
        site_addr,
        "MockMedia",
        domain,
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;

    let search = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb/550?media_type=movie&page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(search.status, StatusCode::OK, "{}", search.text());
    let body = search.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 1);
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);
    assert_eq!(body["items"][0]["torrent_info"]["category"], "movie");

    let old_route = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb-550?media_type=movie",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(old_route.status, StatusCode::NOT_FOUND);

    let cache = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache?page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    let item = &cache["items"][0];
    let hash = item["hash"].as_str().expect("hash");
    assert_eq!(item["media_type"], "movie");
    assert_eq!(item["media_source"], "tmdb");
    assert_eq!(item["media_id"], "550");
    assert!(item.get("music_type").is_none());

    let reidentified = app
        .request(
            Method::POST,
            &format!(
                "/api/v1/torrents/cache/{domain}/{hash}/reidentify?media_source=tmdb&media_id=550"
            ),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        reidentified.status,
        StatusCode::OK,
        "{}",
        reidentified.text()
    );
    let body = reidentified.json();
    assert_eq!(body["media_type"], "movie");
    assert_eq!(body["media_source"], "tmdb");
    assert_eq!(body["media_id"], "550");
    assert!(body.get("music_type").is_none());

    let partial = app
        .request(
            Method::POST,
            &format!("/api/v1/torrents/cache/{domain}/{hash}/reidentify?media_id=550"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(partial.status, StatusCode::UNPROCESSABLE_ENTITY);

    let missing = app
        .request(
            Method::POST,
            &format!("/api/v1/torrents/cache/{domain}/does-not-exist/reidentify"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

fn cookiecloud_router() -> Router {
    Router::new().route("/get/{key}", get(mock_cookiecloud))
}

async fn mock_cookiecloud(AxumPath(_key): AxumPath<String>) -> Json<Value> {
    let passphrase = derive_cookiecloud_key(CC_KEY, CC_PASSWORD);
    let plaintext = json!({
        "cookie_data": {
            "mock.example": [
                {"name": "session", "value": CC_COOKIE, "domain": ".mock.example"}
            ]
        }
    });
    let bytes = serde_json::to_vec(&plaintext).expect("cookiecloud payload encodes");
    let encrypted = encrypt_cookiecloud(&bytes, passphrase.as_bytes(), *b"12345678");
    Json(json!({"encrypted": encrypted}))
}

#[derive(Clone)]
struct CookieCloudMock {
    cookie_data: Arc<Mutex<Value>>,
}

fn dynamic_cookiecloud_router(cookie_data: Arc<Mutex<Value>>) -> Router {
    Router::new()
        .route("/get/{key}", get(mock_dynamic_cookiecloud))
        .with_state(CookieCloudMock { cookie_data })
}

async fn mock_dynamic_cookiecloud(State(mock): State<CookieCloudMock>) -> Json<Value> {
    let passphrase = derive_cookiecloud_key(CC_KEY, CC_PASSWORD);
    let cookie_data = mock.cookie_data.lock().expect("cookie data lock").clone();
    let plaintext = json!({ "cookie_data": cookie_data });
    let bytes = serde_json::to_vec(&plaintext).expect("cookiecloud payload encodes");
    let encrypted = encrypt_cookiecloud(&bytes, passphrase.as_bytes(), *b"12345678");
    Json(json!({"encrypted": encrypted}))
}

async fn configure_cookiecloud(
    app: &TestApp,
    session: &common::Session,
    cc_addr: std::net::SocketAddr,
) {
    put_setting(
        app,
        session,
        "cookiecloud.host",
        json!(format!("http://{cc_addr}")),
    )
    .await;
    put_setting(app, session, "cookiecloud.key", json!(CC_KEY)).await;
    put_setting(app, session, "cookiecloud.password", json!(CC_PASSWORD)).await;
}

fn site_update_events(
    events: &mut tokio::sync::broadcast::Receiver<omni_core::Event>,
) -> Vec<(i64, String)> {
    let mut updates = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.event_type == omni_core::OmniEvent::SiteUpdated {
            updates.push((
                event.data["site_id"].as_i64().expect("site id"),
                event.data["domain"]
                    .as_str()
                    .expect("event domain")
                    .to_owned(),
            ));
        }
    }
    updates
}

#[tokio::test]
async fn cookiecloud_sync_summary_updates_encrypted_cookie() {
    let cc_addr = spawn_router(cookiecloud_router()).await;
    let mock = SiteMock {
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock)).await;
    let app = TestApp::new("cookiecloud").await;
    let (admin, _) = app.bootstrap_admin("cookiecloud").await;

    let missing = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    assert_eq!(missing.json()["code"], "cookiecloud_not_configured");

    let site_id = create_site(
        &app,
        &admin,
        site_addr,
        "CCSite",
        "mock.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;
    let other_site_id = create_site(
        &app,
        &admin,
        site_addr,
        "OtherSite",
        "other.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;
    put_setting(
        &app,
        &admin,
        "cookiecloud.host",
        json!(format!("http://{cc_addr}")),
    )
    .await;
    put_setting(&app, &admin, "cookiecloud.key", json!(CC_KEY)).await;
    put_setting(&app, &admin, "cookiecloud.password", json!(CC_PASSWORD)).await;

    let mut events = app.state.events.subscribe();
    let synced = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(synced.status, StatusCode::OK, "{}", synced.text());
    let body = synced.json();
    assert!(body["message"].as_str().expect("message").contains("1"));
    assert_eq!(body["updated_sites"], 1);
    let mut updated_site_ids = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.event_type == omni_core::OmniEvent::SiteUpdated {
            updated_site_ids.push(event.data["site_id"].as_i64().expect("site id"));
        }
    }
    assert_eq!(updated_site_ids, [site_id]);
    assert!(!updated_site_ids.contains(&other_site_id));
    assert_eq!(body["domain_count"], 1);
    assert_eq!(body["skipped_expired"], 0);
    assert_eq!(body["skipped_blacklisted"], 0);
    assert_eq!(body["skipped_cloudflare"], 0);

    let raw: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_one(app.state.db.pool())
        .await
        .expect("raw cookie");
    assert!(raw.starts_with("enc:v1:"));
    assert!(!raw.contains(CC_COOKIE));
    let site = app
        .request(
            Method::GET,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(site["cookie"], "[REDACTED]");

    let get_sync = app
        .request(
            Method::GET,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(get_sync.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(get_sync.json()["code"], "method_not_allowed");

    let forbidden = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "cc-viewer", "password": "user-pass-12345678"})),
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::CREATED);
    let viewer = app.login("cc-viewer", "user-pass-12345678").await;
    let denied = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&viewer.access_token),
            None,
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn cookiecloud_sync_is_precise_about_changes_events_and_eviction() {
    let cookie_data = Arc::new(Mutex::new(json!({
        "mock.example": [
            {"name": "session", "value": CC_COOKIE, "domain": ".mock.example"}
        ]
    })));
    let cc_addr = spawn_router(dynamic_cookiecloud_router(Arc::clone(&cookie_data))).await;
    let mock = SiteMock {
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock)).await;
    let app = TestApp::new("cookiecloud-precise").await;
    let (admin, _) = app.bootstrap_admin("cookiecloud-precise").await;
    let site_id = create_site(
        &app,
        &admin,
        site_addr,
        "CCSite",
        "mock.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;
    let other_site_id = create_site(
        &app,
        &admin,
        site_addr,
        "OtherSite",
        "other.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;
    configure_cookiecloud(&app, &admin, cc_addr).await;
    let controls = app.state.http.controls();

    // 首次同步：NULL -> Cookie，活跃站点发生变化，必须 evict 并发布事件。
    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    let _ = controls.state(other_site_id, omni_clients::SiteRateLimits::default());
    assert_eq!(controls.len(), 2);
    let mut events = app.state.events.subscribe();
    let first = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(first.json()["updated_sites"], 1);
    assert_eq!(
        site_update_events(&mut events),
        [(site_id, "mock.example".to_owned())]
    );
    assert_eq!(
        controls.len(),
        1,
        "only the changed active site control state may be evicted"
    );

    // 第二次相同同步：不写库、不发事件、不 evict 控制状态。
    sqlx::query("UPDATE sites SET updated_at = 1")
        .execute(app.state.db.pool())
        .await
        .expect("reset updated_at");
    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    assert_eq!(controls.len(), 2);
    let second = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let second_body = second.json();
    assert_eq!(second_body["updated_sites"], 0);
    assert!(
        second_body["message"]
            .as_str()
            .expect("message")
            .contains("更新 0 个站点")
    );
    assert!(site_update_events(&mut events).is_empty());
    assert_eq!(
        controls.len(),
        2,
        "unchanged sync must not evict any site control state"
    );
    let updated_at: i64 = sqlx::query_scalar("SELECT updated_at FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_one(app.state.db.pool())
        .await
        .expect("updated_at");
    assert_eq!(
        updated_at, 1,
        "unchanged sync must not refresh site updated_at"
    );

    // Cookie 明文变化：活跃站点写库、发事件并 evict 其控制状态。
    *cookie_data.lock().expect("cookie data lock") = json!({
        "mock.example": [
            {"name": "session", "value": "cc-rotated", "domain": ".mock.example"}
        ]
    });
    let rotated = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.text());
    assert_eq!(rotated.json()["updated_sites"], 1);
    assert_eq!(
        site_update_events(&mut events),
        [(site_id, "mock.example".to_owned())]
    );
    assert_eq!(
        controls.len(),
        1,
        "changed active site control state must be evicted"
    );
    let stored = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(stored.cookie.as_deref(), Some("session=cc-rotated"));
    assert!(stored.updated_at > 1);
    let untouched = app
        .state
        .sites
        .get_by_id(other_site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(untouched.cookie, None);
    assert_eq!(untouched.updated_at, 1);
}

#[tokio::test]
async fn cookiecloud_sync_updates_disabled_site_without_evicting_its_control_state() {
    let cookie_data = Arc::new(Mutex::new(json!({
        "disabled.example": [
            {"name": "session", "value": "disabled-v1", "domain": ".disabled.example"}
        ]
    })));
    let cc_addr = spawn_router(dynamic_cookiecloud_router(Arc::clone(&cookie_data))).await;
    let mock = SiteMock {
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock)).await;
    let app = TestApp::new("cookiecloud-disabled").await;
    let (admin, _) = app.bootstrap_admin("cookiecloud-disabled").await;
    let site_id = create_site(
        &app,
        &admin,
        site_addr,
        "DisabledCC",
        "disabled.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_active": false})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    configure_cookiecloud(&app, &admin, cc_addr).await;
    let controls = app.state.http.controls();

    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    assert_eq!(controls.len(), 1);
    let mut events = app.state.events.subscribe();
    let synced = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(synced.status, StatusCode::OK, "{}", synced.text());
    assert_eq!(synced.json()["updated_sites"], 1);
    assert_eq!(
        site_update_events(&mut events),
        [(site_id, "disabled.example".to_owned())]
    );
    assert_eq!(
        controls.len(),
        1,
        "disabled site control state must not be evicted"
    );
    let stored = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(stored.cookie.as_deref(), Some("session=disabled-v1"));
    assert!(!stored.is_active);

    // 禁用站点再次换 Cookie：仍写库、仍发事件、仍不 evict。
    sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
        .bind(site_id)
        .execute(app.state.db.pool())
        .await
        .expect("reset updated_at");
    *cookie_data.lock().expect("cookie data lock") = json!({
        "disabled.example": [
            {"name": "session", "value": "disabled-v2", "domain": ".disabled.example"}
        ]
    });
    let synced = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(synced.status, StatusCode::OK, "{}", synced.text());
    assert_eq!(synced.json()["updated_sites"], 1);
    assert_eq!(
        site_update_events(&mut events),
        [(site_id, "disabled.example".to_owned())]
    );
    assert_eq!(
        controls.len(),
        1,
        "disabled site control state must survive repeated syncs"
    );
    let stored = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(stored.cookie.as_deref(), Some("session=disabled-v2"));
    assert!(!stored.is_active);
    assert!(stored.updated_at > 1);
}

#[tokio::test]
async fn set_cookie_skips_unchanged_plaintext_and_ua_but_updates_when_either_changes() {
    let app = TestApp::new("set-cookie-noop").await;
    let (admin, _) = app.bootstrap_admin("set-cookie-noop").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "CookieNoop",
                "domain": "cookie-noop.example",
                "url": "https://cookie-noop.example/",
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let site_id = created.json()["id"].as_i64().expect("site id");
    let controls = app.state.http.controls();
    let cookie_url = format!("/api/v1/sites/{site_id}/cookie");

    let first = app
        .request(
            Method::PUT,
            &cookie_url,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "session=alpha", "ua": "UA/1"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::NO_CONTENT, "{}", first.text());
    assert_eq!(controls.len(), 0, "changed cookie must evict control state");

    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
        .bind(site_id)
        .execute(app.state.db.pool())
        .await
        .expect("reset updated_at");
    let mut events = app.state.events.subscribe();

    for body in [
        json!({"cookie": "session=alpha"}),
        json!({"cookie": "session=alpha", "ua": "UA/1"}),
    ] {
        let same = app
            .request(
                Method::PUT,
                &cookie_url,
                Auth::Bearer(&admin.access_token),
                Some(&body),
            )
            .await;
        assert_eq!(same.status, StatusCode::NO_CONTENT, "{}", same.text());
        assert_eq!(
            controls.len(),
            1,
            "unchanged set_cookie must not evict control state"
        );
        assert!(
            site_update_events(&mut events).is_empty(),
            "unchanged set_cookie must not publish site_updated"
        );
        let updated_at: i64 = sqlx::query_scalar("SELECT updated_at FROM sites WHERE id = ?")
            .bind(site_id)
            .fetch_one(app.state.db.pool())
            .await
            .expect("updated_at");
        assert_eq!(
            updated_at, 1,
            "unchanged set_cookie must not refresh updated_at"
        );
    }

    let ua_changed = app
        .request(
            Method::PUT,
            &cookie_url,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "session=alpha", "ua": "UA/2"})),
        )
        .await;
    assert_eq!(
        ua_changed.status,
        StatusCode::NO_CONTENT,
        "{}",
        ua_changed.text()
    );
    assert_eq!(controls.len(), 0, "UA change must evict site control state");
    assert_eq!(
        site_update_events(&mut events),
        [(site_id, "cookie-noop.example".to_owned())]
    );
    let stored = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(stored.cookie.as_deref(), Some("session=alpha"));
    assert_eq!(stored.ua.as_deref(), Some("UA/2"));
    assert!(stored.updated_at > 1);

    let missing = app
        .request(
            Method::PUT,
            "/api/v1/sites/999999/cookie",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "session=alpha"})),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn search_pagination_is_local_and_source_page_maps_upstream() {
    let site_addr = spawn_router(paged_site_router()).await;
    let tmdb_addr = spawn_router(tmdb_router()).await;
    let app = TestApp::new("search-pagination").await;
    let (admin, _) = app.bootstrap_admin("search-pagination").await;
    configure_tmdb(&app, &admin, tmdb_addr).await;
    let site_id = create_site(
        &app,
        &admin,
        site_addr,
        "PagedSite",
        "paged.example",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;

    let title = app
        .request(
            Method::GET,
            "/api/v1/search/title?keyword=Fight&media_type=电影&page=2&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(title.status, StatusCode::OK, "{}", title.text());
    let body = title.json();
    assert_eq!(body["page"], 2);
    assert_eq!(body["page_size"], 20);
    assert_eq!(body["total"], 60);
    let items = body["items"].as_array().expect("title items");
    assert_eq!(items.len(), 20);
    assert_eq!(
        items[0]["torrent_info"]["title"],
        "Fight Club 1999 1080p WEB-DL X21"
    );
    assert_eq!(
        items[19]["torrent_info"]["title"],
        "Fight Club 1999 1080p WEB-DL X40"
    );

    let source = app
        .request(
            Method::GET,
            "/api/v1/search/title?keyword=Fight&media_type=电影&source_page=2&page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(source.status, StatusCode::OK, "{}", source.text());
    let body = source.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["total"], 20);
    let items = body["items"].as_array().expect("source page items");
    assert_eq!(items.len(), 20);
    assert_eq!(
        items[0]["torrent_info"]["title"],
        "Fight Club 1999 1080p WEB-DL Y01"
    );

    let invalid_source_page = app
        .request(
            Method::GET,
            "/api/v1/search/title?keyword=Fight&source_page=0",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(invalid_source_page.status, StatusCode::UNPROCESSABLE_ENTITY);
    let invalid_body = invalid_source_page.json();
    assert_eq!(
        invalid_body["details"][0]["location"],
        json!(["query", "source_page"]),
        "source_page validation must name source_page, not page"
    );

    let media = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb/550?media_type=movie&page=2&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(media.status, StatusCode::OK, "{}", media.text());
    let body = media.json();
    assert_eq!(body["page"], 2);
    assert_eq!(body["page_size"], 20);
    assert_eq!(body["total"], 60);
    let items = body["items"].as_array().expect("media items");
    assert_eq!(items.len(), 20);
    assert_eq!(
        items[0]["torrent_info"]["title"],
        "Fight Club 1999 1080p WEB-DL X21"
    );

    let media_source = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb/550?media_type=movie&source_page=2&page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        media_source.status,
        StatusCode::OK,
        "{}",
        media_source.text()
    );
    let body = media_source.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["total"], 20);
    let items = body["items"].as_array().expect("media source items");
    assert_eq!(items.len(), 20);
    assert_eq!(
        items[0]["torrent_info"]["title"],
        "Fight Club 1999 1080p WEB-DL Y01"
    );

    let invalid_media_source = app
        .request(
            Method::GET,
            "/api/v1/search/media/tmdb/550?media_type=movie&source_page=0",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        invalid_media_source.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let invalid_media_body = invalid_media_source.json();
    assert_eq!(
        invalid_media_body["details"][0]["location"],
        json!(["query", "source_page"])
    );

    let resources = app
        .request(
            Method::GET,
            &format!("/api/v1/sites/{site_id}/resources?page=2&page_size=5&media_type=电影"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(resources.status, StatusCode::OK, "{}", resources.text());
    let body = resources.json();
    assert_eq!(body["page"], 2);
    assert_eq!(body["page_size"], 5);
    assert_eq!(body["total"], 20);
    let items = body["items"].as_array().expect("resource items");
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["title"], "Fight Club 1999 1080p WEB-DL Y01");
    assert_eq!(items[4]["title"], "Fight Club 1999 1080p WEB-DL Y05");

    for path in [
        "/api/v1/search/title/stream?keyword=Fight&page_size=1",
        "/api/v1/search/title/stream?keyword=Fight&page=1",
        "/api/v1/search/media/tmdb/550/stream?media_type=movie&page_size=1",
        "/api/v1/search/media/tmdb/550/stream?media_type=movie&page=1",
    ] {
        let response = app
            .request(Method::GET, path, Auth::Cookie(&admin.cookie), None)
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "SSE must reject page/page_size: {path}"
        );
    }
}

#[tokio::test]
async fn recognize_explicit_sources_propagate_provider_errors() {
    let app = TestApp::new("recognize-sources").await;
    let (admin, _) = app.bootstrap_admin("recognize-sources").await;

    let default = app
        .request(
            Method::GET,
            "/api/v1/media/recognize?title=Fight%20Club%201999%201080p",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(default.status, StatusCode::OK, "{}", default.text());
    let body = default.json();
    assert!(body["meta_info"].is_object());
    assert!(body.get("media_info").is_some());
    assert!(
        body["media_info"].is_null(),
        "default best-effort may degrade to null"
    );

    for path in [
        "/api/v1/media/recognize?title=Fight%20Club%201999%201080p&sources=tmdb",
        "/api/v1/media/recognize-path?path=Fight.Club.1999.1080p.mkv&sources=tmdb",
    ] {
        let response = app
            .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(
            response.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "explicit unconfigured source must propagate provider error: {path}: {}",
            response.text()
        );
        assert_eq!(response.json()["code"], "provider_unavailable");
    }

    for path in [
        "/api/v1/media/recognize?title=Fight&sources=",
        "/api/v1/media/recognize?title=Fight&sources=,",
        "/api/v1/media/recognize-path?path=Fight.mkv&sources=tmdb,",
        "/api/v1/media/recognize?title=Fight&sources=tmdb,",
    ] {
        let response = app
            .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid sources must be 422: {path}"
        );
    }

    let tmdb_addr = spawn_router(tmdb_router()).await;
    configure_tmdb(&app, &admin, tmdb_addr).await;
    let configured = app
        .request(
            Method::GET,
            "/api/v1/media/recognize?title=Fight%20Club%201999%201080p&sources=tmdb",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(configured.status, StatusCode::OK, "{}", configured.text());
    assert!(configured.json()["media_info"].is_object());
}

#[tokio::test]
async fn set_cookie_self_heals_corrupted_ciphertext_and_refreshes_state() {
    let app = TestApp::new("set-cookie-heal").await;
    let (admin, _) = app.bootstrap_admin("set-cookie-heal").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "CookieHeal",
                "domain": "cookie-heal.example",
                "url": "https://cookie-heal.example/",
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let site_id = created.json()["id"].as_i64().expect("site id");
    let cookie_url = format!("/api/v1/sites/{site_id}/cookie");
    let first = app
        .request(
            Method::PUT,
            &cookie_url,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "old-cookie", "ua": "UA/1"})),
        )
        .await;
    assert_eq!(first.status, StatusCode::NO_CONTENT, "{}", first.text());

    let controls = app.state.http.controls();
    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    assert_eq!(
        controls.len(),
        1,
        "control state must exist before eviction"
    );
    sqlx::query(
        "UPDATE sites SET cookie = 'enc:v1:not-a-valid-ciphertext', updated_at = 1 WHERE id = ?",
    )
    .bind(site_id)
    .execute(app.state.db.pool())
    .await
    .expect("corrupt cookie");
    assert!(
        app.state.sites.get_by_id(site_id).await.is_err(),
        "full record read must still fail closed on corrupted cookie ciphertext"
    );
    let mut events = app.state.events.subscribe();

    let healed = app
        .request(
            Method::PUT,
            &cookie_url,
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "recovered-cookie"})),
        )
        .await;
    assert_eq!(healed.status, StatusCode::NO_CONTENT, "{}", healed.text());
    assert_eq!(
        site_update_events(&mut events),
        [(site_id, "cookie-heal.example".to_owned())],
        "self-healed cookie must publish site_updated exactly once"
    );
    assert_eq!(
        controls.len(),
        0,
        "self-healed cookie must evict control state"
    );

    let stored = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(stored.cookie.as_deref(), Some("recovered-cookie"));
    assert_eq!(stored.ua.as_deref(), Some("UA/1"));
    assert!(
        stored.updated_at > 1,
        "self-healed cookie must refresh updated_at"
    );
    let raw_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_one(app.state.db.pool())
        .await
        .expect("raw cookie");
    assert_ne!(raw_cookie, "enc:v1:not-a-valid-ciphertext");
    assert!(
        raw_cookie.starts_with("enc:v1:"),
        "healed cookie must be re-encrypted"
    );
}

#[tokio::test]
async fn cookiecloud_sync_dedupes_shared_site_deterministically() {
    let cookie_data = Arc::new(Mutex::new(json!({
        "example.com": [
            {"name": "session", "value": "A", "domain": ".example.com"}
        ],
        "www.news.example.com": [
            {"name": "session", "value": "B", "domain": ".www.news.example.com"}
        ]
    })));
    let cc_addr = spawn_router(dynamic_cookiecloud_router(Arc::clone(&cookie_data))).await;
    let mock = SiteMock {
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock)).await;
    let app = TestApp::new("cookiecloud-dedupe").await;
    let (admin, _) = app.bootstrap_admin("cookiecloud-dedupe").await;
    let site_id = create_site(
        &app,
        &admin,
        site_addr,
        "SharedSite",
        "example.com",
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;
    configure_cookiecloud(&app, &admin, cc_addr).await;
    let cookie_url = format!("/api/v1/sites/{site_id}/cookie");
    let controls = app.state.http.controls();

    for round in 0..4 {
        let reset = app
            .request(
                Method::PUT,
                &cookie_url,
                Auth::Bearer(&admin.access_token),
                Some(&json!({"cookie": "C"})),
            )
            .await;
        assert_eq!(
            reset.status,
            StatusCode::NO_CONTENT,
            "round {round}: {}",
            reset.text()
        );
        sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
            .bind(site_id)
            .execute(app.state.db.pool())
            .await
            .expect("reset updated_at");
        let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
        let mut events = app.state.events.subscribe();

        let synced = app
            .request(
                Method::POST,
                "/api/v1/sites/cookiecloud/sync",
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        assert_eq!(
            synced.status,
            StatusCode::OK,
            "round {round}: {}",
            synced.text()
        );
        let body = synced.json();
        assert_eq!(body["updated_sites"], 1, "round {round}");
        assert_eq!(
            site_update_events(&mut events),
            [(site_id, "example.com".to_owned())],
            "round {round}: event must be published once"
        );
        assert_eq!(
            controls.len(),
            0,
            "round {round}: control state must be evicted once"
        );
        let stored = app
            .state
            .sites
            .get_by_id(site_id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(
            stored.cookie.as_deref(),
            Some("session=A"),
            "round {round}: exact domain example.com must win"
        );
        assert!(stored.updated_at > 1, "round {round}");
    }

    // 净未变：Cookie 已是 A；不得更新、不得刷新 updated_at、不得发事件或驱逐。
    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    let before = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists")
        .updated_at;
    let mut events = app.state.events.subscribe();
    let synced = app
        .request(
            Method::POST,
            "/api/v1/sites/cookiecloud/sync",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(synced.status, StatusCode::OK, "{}", synced.text());
    assert_eq!(synced.json()["updated_sites"], 0);
    assert!(site_update_events(&mut events).is_empty());
    assert_eq!(
        controls.len(),
        1,
        "unchanged cookie must not evict control state"
    );
    let after = app
        .state
        .sites
        .get_by_id(site_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(after.updated_at, before);
    assert_eq!(after.cookie.as_deref(), Some("session=A"));
}

#[derive(Clone)]
struct DynamicDetailMock {
    empty: Arc<std::sync::atomic::AtomicBool>,
    hits: Arc<AtomicUsize>,
}

async fn mock_dynamic_tmdb_movie(
    State(mock): State<DynamicDetailMock>,
    AxumPath(id): AxumPath<String>,
) -> Json<Value> {
    mock.hits.fetch_add(1, Ordering::SeqCst);
    if id == "550" && mock.empty.load(Ordering::SeqCst) {
        Json(json!({"id": 550, "overview": "no title"}))
    } else if id == "550" {
        Json(movie_550())
    } else {
        Json(json!({"id": 1, "title": "Fight Club", "release_date": "1999-10-15"}))
    }
}

fn dynamic_tmdb_router(mock: DynamicDetailMock) -> Router {
    Router::new()
        .route("/movie/{id}", get(mock_dynamic_tmdb_movie))
        .with_state(mock)
}

fn nobody_site_router() -> Router {
    Router::new().route(
        "/api/torrents",
        get(|| async {
            Json(json!({
                "data": [mock_torrent_item("Nobody 2024 1080p WEB-DL", 99)]
            }))
        }),
    )
}

#[tokio::test]
async fn reidentify_torrent_refetches_empty_detail_after_manual_reidentify() {
    let tmdb = DynamicDetailMock {
        empty: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        hits: Arc::new(AtomicUsize::new(0)),
    };
    let tmdb_addr = spawn_router(dynamic_tmdb_router(tmdb.clone())).await;
    let site_addr = spawn_router(nobody_site_router()).await;
    let app = TestApp::new("search-reidentify-empty").await;
    let (admin, _) = app.bootstrap_admin("search-reidentify-empty").await;
    configure_tmdb(&app, &admin, tmdb_addr).await;
    let domain = "nobody-media.example";
    create_site(
        &app,
        &admin,
        site_addr,
        "NobodySite",
        domain,
        "/api/torrents?search={keyword}&page={page}",
    )
    .await;

    let search = app
        .request(
            Method::GET,
            "/api/v1/search/title?keyword=Nobody&media_type=电影&page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(search.status, StatusCode::OK, "{}", search.text());
    let cache = app
        .request(
            Method::GET,
            "/api/v1/torrents/cache?page=1&page_size=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    let hash = cache["items"][0]["hash"].as_str().expect("hash").to_owned();
    let path =
        format!("/api/v1/torrents/cache/{domain}/{hash}/reidentify?media_source=tmdb&media_id=550");

    let first = app
        .request(Method::POST, &path, Auth::Bearer(&admin.access_token), None)
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(tmdb.hits.load(Ordering::SeqCst), 1);

    tmdb.empty.store(false, Ordering::SeqCst);
    let second = app
        .request(Method::POST, &path, Auth::Bearer(&admin.access_token), None)
        .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    assert_eq!(second.json()["media_name"], "Fight Club");
    assert_eq!(
        tmdb.hits.load(Ordering::SeqCst),
        2,
        "manual reidentify must clear empty L1 and refetch detail"
    );
}
