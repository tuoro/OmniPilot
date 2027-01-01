//! Emby / Jellyfin / Plex 媒体服务器驱动测试：鉴权头、连接测试、刷新、判存、上限与脱敏。

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use omni_clients::{
    ClientError, HttpClient, HttpMethod, MAX_RESPONSE_BYTES, MediaLibraryQuery, MediaServerClient,
    MediaServerControlRegistry, MediaServerHttpRequest, ProviderKind,
};
use omni_core::MediaType;
use omni_storage::{MediaServerKind, MediaServerRecord};
use serde_json::{Value, json};
use support::{MockRequest, MockResponse, MockServer};
use url::Url;

const API_KEY: &str = "emby-secret-token-123456";

fn record(kind: MediaServerKind, base_url: &str) -> MediaServerRecord {
    MediaServerRecord {
        id: 7,
        name: "mock".to_owned(),
        kind,
        base_url: base_url.to_owned(),
        api_key: Some(API_KEY.to_owned()),
        is_active: true,
        timeout_secs: 5,
        created_at: 0,
        updated_at: 0,
    }
}

fn client(kind: MediaServerKind, base_url: &str) -> MediaServerClient {
    let http = HttpClient::new(16, 8).expect("http client");
    MediaServerClient::from_record(http, &record(kind, base_url)).expect("media client")
}

fn query_param(request: &MockRequest, name: &str) -> Option<String> {
    request.query_param(name)
}

/// 像真的 Emby 一样按逗号拆开 `IncludeItemTypes`，只返回列出的类型。
fn emby_items(request: &MockRequest, mut items: Vec<Value>) -> MockResponse {
    let types = query_param(request, "IncludeItemTypes").unwrap_or_default();
    items.retain(|item| types.split(',').any(|kind| item["Type"] == kind));
    MockResponse::json(200, json!({ "Items": items }))
}

fn emby_series(request: &MockRequest) -> MockResponse {
    emby_items(
        request,
        vec![json!({
            "Id": "series-1",
            "Name": "Show",
            "Type": "Series",
            "ProductionYear": 2020,
            "ProviderIds": {}
        })],
    )
}

#[tokio::test]
async fn emby_auth_header_test_refresh_and_has_item() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/System/Info" => MockResponse::json(
            200,
            json!({ "ServerName": "Emby Home", "Version": "4.8.0.0" }),
        ),
        "/Library/Refresh" if request.method == "POST" => MockResponse::new(204),
        "/Items" => {
            let items = if query_param(request, "AnyProviderIdEquals").as_deref() == Some("tmdb.42")
            {
                vec![json!({
                    "Name": "Different Name",
                    "Type": "Movie",
                    "ProductionYear": 2020,
                    "ProviderIds": { "Tmdb": "42" }
                })]
            } else {
                match query_param(request, "SearchTerm").as_deref() {
                    Some("Exact Movie") => vec![json!({
                        "Name": "exact   movie",
                        "Type": "Movie",
                        "ProductionYear": 2020,
                        "ProviderIds": {}
                    })],
                    Some("Exact Show") => vec![json!({
                        "Name": "Exact Show",
                        "Type": "Series",
                        "ProductionYear": 2019,
                        "ProviderIds": {}
                    })],
                    Some("Wrong Year") => vec![json!({
                        "Name": "Wrong Year",
                        "Type": "Movie",
                        "ProductionYear": 1999,
                        "ProviderIds": {}
                    })],
                    _ => Vec::new(),
                }
            };
            emby_items(request, items)
        }
        _ => MockResponse::new(404),
    })
    .await;
    let base = server.base_url();
    let media = client(MediaServerKind::Emby, &base);

    let identity = media.test_connection().await.expect("test connection");
    assert_eq!(identity.name, "Emby Home");
    assert_eq!(identity.version.as_deref(), Some("4.8.0.0"));

    media.refresh_library().await.expect("refresh");
    let requests = server.requests();
    let info = requests
        .iter()
        .find(|request| request.path == "/System/Info")
        .expect("info request");
    assert_eq!(
        info.headers.get("x-emby-token").map(String::as_str),
        Some(API_KEY)
    );
    assert!(!info.target.contains(API_KEY), "api key must not be in URL");
    assert_eq!(
        info.headers.get("accept").map(String::as_str),
        Some("application/json")
    );
    let refresh = requests
        .iter()
        .find(|request| request.path == "/Library/Refresh")
        .expect("refresh request");
    assert_eq!(refresh.method, "POST");
    assert_eq!(
        refresh.headers.get("x-emby-token").map(String::as_str),
        Some(API_KEY)
    );

    // provider id 精确判存（标题不一致也命中）。
    let by_id = MediaLibraryQuery::new("Anything", Some(2020), MediaType::Movie, "tmdb", "42");
    assert!(media.has_item(&by_id).await.expect("has item"));
    let id_request = server
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.path == "/Items")
        .expect("items request");
    assert_eq!(
        query_param(&id_request, "AnyProviderIdEquals").as_deref(),
        Some("tmdb.42")
    );
    assert_eq!(
        query_param(&id_request, "IncludeItemTypes").as_deref(),
        Some("Movie,Series")
    );

    // 标题 + 年份回退。
    let exact = MediaLibraryQuery::new("Exact Movie", Some(2020), MediaType::Movie, "douban", "1");
    assert!(media.has_item(&exact).await.expect("exact title"));
    let wrong_year =
        MediaLibraryQuery::new("Exact Movie", Some(2021), MediaType::Movie, "douban", "1");
    assert!(!media.has_item(&wrong_year).await.expect("wrong year"));
    let show = MediaLibraryQuery::new("Exact Show", Some(2019), MediaType::Tv, "douban", "2");
    assert!(media.has_item(&show).await.expect("series"));
    let wrong_type =
        MediaLibraryQuery::new("Exact Show", Some(2019), MediaType::Movie, "douban", "2");
    assert!(!media.has_item(&wrong_type).await.expect("wrong type"));
    // 非 TMDB 数据源不会发 provider id 查询。
    let before = server.request_count();
    let _ = media.has_item(&exact).await.expect("douban");
    let new_requests = &server.requests()[before..];
    assert!(
        new_requests
            .iter()
            .all(|request| query_param(request, "AnyProviderIdEquals").is_none())
    );
}

#[tokio::test]
async fn jellyfin_uses_emby_token_header_and_same_endpoints() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/System/Info" => MockResponse::json(
            200,
            json!({ "ServerName": "Jellyfin Home", "Version": "10.9.0" }),
        ),
        "/Library/Refresh" if request.method == "POST" => MockResponse::new(204),
        "/Items" => emby_items(
            request,
            vec![json!({
                "Name": "Jelly Movie",
                "Type": "Movie",
                "ProductionYear": 2018,
                "ProviderIds": { "tmdb": "55" }
            })],
        ),
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Jellyfin, &server.base_url());
    let identity = media.test_connection().await.expect("test connection");
    assert_eq!(identity.name, "Jellyfin Home");
    assert_eq!(identity.version.as_deref(), Some("10.9.0"));
    media.refresh_library().await.expect("refresh");
    let by_id = MediaLibraryQuery::new("Jelly Movie", Some(2018), MediaType::Movie, "tmdb", "55");
    assert!(media.has_item(&by_id).await.expect("has item"));
    for request in server.requests() {
        assert_eq!(
            request.headers.get("x-emby-token").map(String::as_str),
            Some(API_KEY)
        );
        assert!(!request.target.contains(API_KEY));
        assert!(!request.headers.contains_key("x-plex-token"));
    }
}

#[tokio::test]
async fn plex_auth_headers_identity_refresh_and_has_item_fallbacks() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/identity" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "version": "1.40.0", "machineIdentifier": "machine-1" } }),
        ),
        "/" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "friendlyName": "Plex Home", "version": "1.40.0" } }),
        ),
        "/library/sections/all/refresh" if request.method == "GET" => MockResponse::new(200),
        "/library/all" => MockResponse::new(404),
        "/hubs/search" => {
            let term = query_param(request, "query").unwrap_or_default();
            let hubs = match term.as_str() {
                "Plex Movie" | "Plex Show" => json!([
                    { "type": "movie", "Metadata": [{
                        "type": "movie", "title": "Plex Movie", "year": 2021, "guid": "plex://movie/abc"
                    }] },
                    { "type": "show", "Metadata": [{
                        "type": "show", "title": "Plex Show", "year": 2020, "guid": "plex://show/xyz"
                    }] }
                ]),
                "Other" => json!([
                    { "type": "movie", "Metadata": [{
                        "type": "movie", "title": "Other", "year": 2001, "guid": "com.plexapp.agents.themoviedb://77?lang=en"
                    }] }
                ]),
                _ => json!([]),
            };
            MockResponse::json(200, json!({ "MediaContainer": { "Hub": hubs } }))
        }
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Plex, &server.base_url());
    let identity = media.test_connection().await.expect("test connection");
    assert_eq!(identity.name, "Plex Home");
    assert_eq!(identity.version.as_deref(), Some("1.40.0"));
    media.refresh_library().await.expect("refresh");
    assert_eq!(
        server.paths(),
        vec![
            "/identity".to_owned(),
            "/".to_owned(),
            "/library/sections/all/refresh".to_owned()
        ]
    );

    let movie = MediaLibraryQuery::new("Plex Movie", Some(2021), MediaType::Movie, "douban", "1");
    assert!(media.has_item(&movie).await.expect("movie"));
    let wrong_year =
        MediaLibraryQuery::new("Plex Movie", Some(2022), MediaType::Movie, "douban", "1");
    assert!(!media.has_item(&wrong_year).await.expect("wrong year"));
    let show = MediaLibraryQuery::new("Plex Show", Some(2020), MediaType::Tv, "douban", "2");
    assert!(media.has_item(&show).await.expect("show"));
    let guid = MediaLibraryQuery::new("Other", None, MediaType::Movie, "tmdb", "77");
    assert!(media.has_item(&guid).await.expect("guid match"));

    let requests = server.requests();
    let identity_request = requests
        .iter()
        .find(|request| request.path == "/identity")
        .expect("identity request");
    assert_eq!(
        identity_request
            .headers
            .get("x-plex-token")
            .map(String::as_str),
        Some(API_KEY)
    );
    assert_eq!(
        identity_request.headers.get("accept").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        identity_request
            .headers
            .get("x-plex-product")
            .map(String::as_str),
        Some("OmniPilot")
    );
    for request in &requests {
        assert!(
            !request.target.contains(API_KEY),
            "token must not be in URL"
        );
        assert!(request.query_param("api_key").is_none());
        assert!(request.query_param("X-Plex-Token").is_none());
    }
    let refresh = requests
        .iter()
        .find(|request| request.path == "/library/sections/all/refresh")
        .expect("refresh request");
    assert_eq!(refresh.method, "GET");
}

#[tokio::test]
async fn rejects_unsafe_base_url_and_redacts_debug_and_errors() {
    let http = HttpClient::new(4, 4).expect("http");
    for bad in [
        "http://user:pass@127.0.0.1:8096",
        "http://127.0.0.1:8096/?api_key=leak",
        "http://127.0.0.1:8096/#frag",
        "file:///etc/passwd",
        "not a url",
    ] {
        let error =
            MediaServerClient::from_record(http.clone(), &record(MediaServerKind::Emby, bad))
                .expect_err("unsafe base url");
        assert!(!error.to_string().contains("leak"));
    }
    let media = client(MediaServerKind::Emby, "http://127.0.0.1:1");
    let debug = format!("{media:?}");
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains(API_KEY));

    // 错误响应体包含密钥：错误信息必须脱敏且截断。
    let long_secret_body = format!("invalid token {API_KEY} {}", "x".repeat(10_000));
    let server = MockServer::start(move |_| MockResponse::text(500, &long_secret_body)).await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let error = media.test_connection().await.expect_err("500");
    let text = error.to_string();
    assert!(!text.contains(API_KEY), "api key leaked: {text}");
    assert!(text.contains("[REDACTED]"));
    assert!(
        text.chars().count() < 600,
        "error must be truncated: {text}"
    );

    // Debug for the request type never echoes URL/headers/secrets.
    let url = Url::parse("http://127.0.0.1/Items?api_key=secret").expect("url");
    let headers = [("X-Emby-Token", API_KEY)];
    let request = MediaServerHttpRequest {
        server_id: 1,
        method: HttpMethod::Get,
        url: &url,
        headers: &headers,
        timeout: Duration::from_secs(1),
        secrets: &[API_KEY],
    };
    let debug = format!("{request:?}");
    assert!(!debug.contains("api_key=secret"));
    assert!(!debug.contains(API_KEY));
    assert!(debug.contains("X-Emby-Token"));
}

#[tokio::test]
async fn enforces_four_mib_response_cap() {
    let big = vec![b'a'; MAX_RESPONSE_BYTES + 1];
    let server = MockServer::start(move |_| MockResponse::new(200).body(big.clone())).await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let error = media
        .test_connection()
        .await
        .expect_err("oversized response");
    assert!(
        matches!(
            error,
            omni_clients::ClientError::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES
        ),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn control_registry_is_bounded_and_evicts_breaker_state() {
    let registry = MediaServerControlRegistry::new();
    for id in 1..=200 {
        let _ = registry.state(id);
    }
    assert!(
        registry.len() <= 64,
        "registry exceeded bound: {}",
        registry.len()
    );
    let first = registry.state(9_999);
    registry.evict(9_999);
    let second = registry.state(9_999);
    assert!(!Arc::ptr_eq(&first, &second), "evict must drop old state");

    let http = HttpClient::new(4, 4).expect("http");
    let before = http.media_server_controls().state(7);
    http.evict_media_server(7);
    let after = http.media_server_controls().state(7);
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(ProviderKind::MediaServer.as_str(), "media_server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_server_concurrency_is_capped_at_four() {
    let current = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let handler_current = Arc::clone(&current);
    let handler_peak = Arc::clone(&peak);
    let server = MockServer::start(move |_| {
        let now = handler_current.fetch_add(1, Ordering::SeqCst) + 1;
        handler_peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        handler_current.fetch_sub(1, Ordering::SeqCst);
        MockResponse::json(200, json!({ "ServerName": "Slow", "Version": "1" }))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let mut handles = Vec::new();
    for _ in 0..8 {
        let media = media.clone();
        handles.push(tokio::spawn(async move { media.test_connection().await }));
    }
    for handle in handles {
        handle.await.expect("join").expect("connection");
    }
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= 4, "per-server concurrency exceeded 4: {peak}");
    assert!(peak >= 2, "requests should still run concurrently: {peak}");
}

#[tokio::test]
async fn server_error_with_leading_spaces_never_leaks_key_prefix() {
    let key = "A1B2C3D4E5F60718293A4B5C6D7E8F90";
    let body = format!("{}{key}", " ".repeat(65_536 - 31));
    let server =
        MockServer::start(move |_| MockResponse::new(500).body(body.clone().into_bytes())).await;
    let http = HttpClient::new(16, 8).expect("http client");
    let mut media_record = record(MediaServerKind::Emby, &server.base_url());
    media_record.api_key = Some(key.to_owned());
    let media = MediaServerClient::from_record(http, &media_record).expect("media client");
    let error = media.test_connection().await.expect_err("500 must fail");
    let display = format!("{error}");
    let debug = format!("{error:?}");
    for text in [&display, &debug] {
        assert!(!text.contains(key), "full key leaked: {text}");
        assert!(
            !text.contains("A1B2C3D4E5F60718293A4B5C6D7E8F"),
            "key prefix leaked: {text}"
        );
        assert!(
            !text.contains("A1B2C3D4E5F60718293A4B5C6D7E8"),
            "short key prefix leaked: {text}"
        );
    }
    assert!(
        display.contains("[REDACTED]"),
        "unexpected message: {display}"
    );
}

#[tokio::test]
async fn emby_and_jellyfin_episode_lookup_filters_virtual_and_expands_ranges() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/Items" => emby_series(request),
        "/Shows/series-1/Episodes" => MockResponse::json(
            200,
            json!({ "Items": [
                {"Type": "Episode", "IndexNumber": 1, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 2, "ParentIndexNumber": 2, "LocationType": "Virtual"},
                {"Type": "Episode", "IndexNumber": 3, "IndexNumberEnd": 4, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 9, "ParentIndexNumber": 1, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 20000, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 0, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 5, "IndexNumberEnd": 2, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 6, "IndexNumberEnd": 0, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 7, "LocationType": "FileSystem"}
            ] }),
        ),
        _ => MockResponse::new(404),
    })
    .await;
    let base = server.base_url();
    for kind in [MediaServerKind::Emby, MediaServerKind::Jellyfin] {
        let media = client(kind, &base);
        let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
        assert_eq!(
            media.library_episodes(&season, 2).await.expect("episodes"),
            vec![1, 3, 4, 5, 6],
            "{kind:?}"
        );
        let request = server
            .requests()
            .into_iter()
            .rev()
            .find(|request| request.path == "/Shows/series-1/Episodes")
            .expect("episodes request");
        assert_eq!(query_param(&request, "Season").as_deref(), Some("2"));
        assert_eq!(query_param(&request, "IsMissing").as_deref(), Some("false"));
        assert_eq!(query_param(&request, "Limit").as_deref(), Some("1000"));

        assert_eq!(
            media
                .library_episodes(&season, 1)
                .await
                .expect("season one"),
            vec![9],
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn emby_episode_lookup_unions_overlapping_ranges_without_losing_episodes() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/Items" => emby_series(request),
        "/Shows/series-1/Episodes" => MockResponse::json(
            200,
            json!({ "Items": [
                {"Type": "Episode", "IndexNumber": 1, "IndexNumberEnd": 600, "ParentIndexNumber": 2, "LocationType": "FileSystem"},
                {"Type": "Episode", "IndexNumber": 1, "IndexNumberEnd": 1000, "ParentIndexNumber": 2, "LocationType": "FileSystem"}
            ] }),
        ),
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=1_000).collect::<Vec<u32>>()
    );
}

#[tokio::test]
async fn emby_episode_lookup_paginates_past_one_thousand() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/Items" => emby_series(request),
        "/Shows/series-1/Episodes" => {
            let start: u32 = query_param(request, "StartIndex")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let items: Vec<Value> = (start + 1..=start + 1_000)
                .take_while(|episode| *episode <= 1_100)
                .map(|episode| {
                    json!({
                        "Type": "Episode",
                        "IndexNumber": episode,
                        "ParentIndexNumber": 2,
                        "LocationType": "FileSystem"
                    })
                })
                .collect();
            MockResponse::json(200, json!({ "Items": items, "TotalRecordCount": 1_100 }))
        }
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    let episodes = media.library_episodes(&season, 2).await.expect("episodes");
    assert_eq!(episodes, (1..=1_100).collect::<Vec<u32>>());
    let requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/Shows/series-1/Episodes")
        .collect();
    assert!(requests.len() >= 2, "must request a second page");
    assert_eq!(
        query_param(&requests[1], "StartIndex").as_deref(),
        Some("1000")
    );
}

#[tokio::test]
async fn emby_episode_lookup_rejects_missing_items() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/Items" => emby_series(request),
        "/Shows/series-1/Episodes" => MockResponse::json(200, json!({})),
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    let error = media
        .library_episodes(&season, 2)
        .await
        .expect_err("missing Items is an invalid response");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn plex_episode_lookup_paginates_past_one_thousand() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/library/all" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [{
                "type": "show",
                "title": "Plex Show",
                "year": 2020,
                "ratingKey": "42",
                "guid": "plex://show/xyz"
            }] } }),
        ),
        "/library/metadata/42/children" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [
                {"type": "season", "index": 2, "ratingKey": "422"}
            ] } }),
        ),
        "/library/metadata/422/children" => {
            let start: u32 = query_param(request, "X-Plex-Container-Start")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let items: Vec<Value> = (start + 1..=start + 1_000)
                .take_while(|episode| *episode <= 1_100)
                .map(|episode| {
                    json!({
                        "type": "episode",
                        "parentIndex": 2,
                        "index": episode,
                        "Media": [{"id": 1}]
                    })
                })
                .collect();
            MockResponse::json(
                200,
                json!({ "MediaContainer": { "totalSize": 1_100, "Metadata": items } }),
            )
        }
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Plex, &server.base_url());
    let season = MediaLibraryQuery::new("Plex Show", Some(2020), MediaType::Tv, "douban", "1");
    let episodes = media.library_episodes(&season, 2).await.expect("episodes");
    assert_eq!(episodes, (1..=1_100).collect::<Vec<u32>>());
    let requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/library/metadata/422/children")
        .collect();
    assert!(requests.len() >= 2, "must request a second page");
    assert_eq!(
        query_param(&requests[1], "X-Plex-Container-Start").as_deref(),
        Some("1000")
    );
}

#[tokio::test]
async fn plex_episode_lookup_reads_only_target_season() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/library/all" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [{
                "type": "show",
                "title": "Plex Show",
                "year": 2020,
                "ratingKey": "42",
                "guid": "plex://show/xyz"
            }] } }),
        ),
        "/library/metadata/42/children" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [
                {"type": "season", "index": 1, "ratingKey": "421"},
                {"type": "season", "index": 2, "ratingKey": "422"},
                {"type": "season", "title": "All episodes", "ratingKey": "42"}
            ] } }),
        ),
        "/library/metadata/422/children" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [
                {"type": "episode", "parentIndex": 2, "index": 1, "Media": [{"id": 1}]},
                {"type": "episode", "parentIndex": 1, "index": 9, "Media": [{"id": 2}]},
                {"type": "episode", "parentIndex": 2, "index": 2, "Media": []},
                {"type": "episode", "parentIndex": 2, "index": 3},
                {"type": "episode", "parentIndex": 2, "index": 0},
                {"type": "episode", "index": 7, "Media": [{"id": 3}]}
            ] } }),
        ),
        "/library/metadata/421/children" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [
                {"type": "episode", "parentIndex": 1, "index": 9, "Media": [{"id": 2}]}
            ] } }),
        ),
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Plex, &server.base_url());
    let season = MediaLibraryQuery::new("Plex Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        vec![1, 3]
    );
    let requests = server.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == "/library/metadata/42/children")
            .count(),
        2,
        "short page without total must try once more, then stop on the repeated page"
    );
    let season_list = requests
        .iter()
        .find(|request| request.path == "/library/metadata/42/children")
        .expect("show children request");
    assert!(
        requests
            .iter()
            .all(|request| query_param(request, "excludeAllLeaves").is_none()),
        "Plex children requests must not send excludeAllLeaves"
    );
    assert_eq!(
        query_param(season_list, "X-Plex-Container-Start").as_deref(),
        Some("0")
    );
    assert_eq!(
        query_param(season_list, "X-Plex-Container-Size").as_deref(),
        Some("1000")
    );
    let season_children = requests
        .iter()
        .find(|request| request.path == "/library/metadata/422/children")
        .expect("season children request");
    assert_eq!(
        query_param(season_children, "X-Plex-Container-Size").as_deref(),
        Some("1000")
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.path.ends_with("/allLeaves")),
        "long shows must not be read through allLeaves"
    );
    assert_eq!(
        media
            .library_episodes(&season, 1)
            .await
            .expect("season one"),
        vec![9]
    );

    // /library/all 不可用时仍走现有 /hubs/search 回退。
    let fallback = MockServer::start(|request| match request.path.as_str() {
        "/library/all" => MockResponse::new(404),
        "/hubs/search" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Hub": [{ "Metadata": [{
                "type": "show",
                "title": "Plex Show",
                "year": 2020,
                "ratingKey": "42",
                "guid": "plex://show/xyz"
            }] }] } }),
        ),
        "/library/metadata/42/children" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [
                {"type": "season", "index": 2, "ratingKey": "422"}
            ] } }),
        ),
        "/library/metadata/422/children" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [
                {"type": "episode", "parentIndex": 2, "index": 4}
            ] } }),
        ),
        _ => MockResponse::new(404),
    })
    .await;
    let fallback_media = client(MediaServerKind::Plex, &fallback.base_url());
    assert_eq!(
        fallback_media
            .library_episodes(&season, 2)
            .await
            .expect("fallback episodes"),
        vec![4]
    );
}

fn emby_episode_page(
    request: &MockRequest,
    cap: usize,
    total: usize,
    reported_total: Option<usize>,
    season_for: impl Fn(usize) -> (i64, i64),
) -> MockResponse {
    let start = query_param(request, "StartIndex")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let items: Vec<Value> = (start..start.saturating_add(cap).min(total))
        .map(|index| {
            let (season, episode) = season_for(index);
            json!({
                "Id": format!("episode-{index}"),
                "Type": "Episode",
                "IndexNumber": episode,
                "ParentIndexNumber": season,
                "LocationType": "FileSystem"
            })
        })
        .collect();
    let mut body = json!({ "Items": items });
    if let Some(reported_total) = reported_total {
        body["TotalRecordCount"] = json!(reported_total);
    }
    MockResponse::json(200, body)
}

async fn emby_series_server(
    handler: impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
) -> MockServer {
    MockServer::start(move |request| match request.path.as_str() {
        "/Items" => emby_series(request),
        "/Shows/series-1/Episodes" => handler(request),
        _ => MockResponse::new(404),
    })
    .await
}

fn episode_requests(server: &MockServer) -> usize {
    server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/Shows/series-1/Episodes")
        .count()
}

#[tokio::test]
async fn emby_episode_lookup_keeps_paging_when_server_caps_page_size() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 500, 600, Some(600), |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=600).collect::<Vec<u32>>()
    );
    assert_eq!(episode_requests(&server), 2, "500 + 100 reaches the total");
}

#[tokio::test]
async fn emby_episode_lookup_treats_zero_total_as_unknown() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 2, 4, Some(0), |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        vec![1, 2, 3, 4],
        "TotalRecordCount=0 must not be read as an empty result"
    );
    assert_eq!(episode_requests(&server), 3, "2 + 2 + empty page");
}

#[tokio::test]
async fn emby_episode_lookup_keeps_paging_without_total_until_empty() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 500, 600, None, |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=600).collect::<Vec<u32>>()
    );
    assert_eq!(
        episode_requests(&server),
        3,
        "500 + 100 + empty page must stop"
    );
}

#[tokio::test]
async fn emby_episode_lookup_stops_when_server_repeats_a_page() {
    let server = emby_series_server(|request| {
        let mut request = request.clone();
        request.target.clone_from(&request.path);
        emby_episode_page(&request, 500, 500, None, |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=500).collect::<Vec<u32>>()
    );
    assert_eq!(
        episode_requests(&server),
        2,
        "one repeated page is enough to detect ignored paging"
    );
}

#[tokio::test]
async fn emby_episode_lookup_reports_an_endless_server_instead_of_a_partial_result() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 1, usize::MAX, None, |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert!(matches!(
        media.library_episodes(&season, 2).await,
        Err(ClientError::InvalidResponse(_))
    ));
}

#[tokio::test]
async fn emby_episode_lookup_stops_at_exact_total_multiple() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 1000, 1000, Some(1000), |index| {
            (2, index as i64 + 1)
        })
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=1000).collect::<Vec<u32>>()
    );
    assert_eq!(episode_requests(&server), 1, "total is already reached");
}

#[tokio::test]
async fn emby_episode_lookup_stops_on_empty_page_when_total_is_too_high() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 500, 900, Some(1200), |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=900).collect::<Vec<u32>>()
    );
    assert_eq!(episode_requests(&server), 3, "500 + 400 + empty");
}

#[tokio::test]
async fn emby_episode_lookup_pages_past_ten_thousand_whole_show_items() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 1000, 12_000, Some(12_000), |index| {
            if index < 11_000 {
                (1, (index % 1000) as i64 + 1)
            } else {
                (2, (index - 11_000) as i64 + 1)
            }
        })
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=1000).collect::<Vec<u32>>(),
        "the requested season may start after ten thousand whole-show items"
    );
    assert_eq!(episode_requests(&server), 12);
}

#[tokio::test]
async fn emby_episode_lookup_advances_by_actual_page_size() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 1, 5, Some(5), |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=5).collect::<Vec<u32>>()
    );
    assert_eq!(episode_requests(&server), 5);
    let starts: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/Shows/series-1/Episodes")
        .map(|request| query_param(&request, "StartIndex"))
        .collect();
    assert_eq!(
        starts,
        (0..5)
            .map(|start| Some(start.to_string()))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn emby_episode_lookup_empty_library_stops_immediately() {
    let server = emby_series_server(|request| {
        emby_episode_page(request, 500, 0, Some(0), |index| (2, index as i64 + 1))
    })
    .await;
    let media = client(MediaServerKind::Emby, &server.base_url());
    let season = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    assert!(
        media
            .library_episodes(&season, 2)
            .await
            .expect("episodes")
            .is_empty()
    );
    assert_eq!(episode_requests(&server), 1);
}

#[tokio::test]
async fn plex_episode_lookup_keeps_paging_when_server_caps_page_size() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/library/all" => MockResponse::json(
            200,
            json!({ "MediaContainer": { "Metadata": [{
                "type": "show",
                "title": "Plex Show",
                "year": 2020,
                "ratingKey": "42",
                "guid": "plex://show/xyz"
            }] } }),
        ),
        // 每页一季，要找的那一季不在最后一页。
        "/library/metadata/42/children" => {
            let first = query_param(request, "X-Plex-Container-Start").as_deref() == Some("0");
            let (index, key) = if first { (2, "422") } else { (3, "423") };
            MockResponse::json(
                200,
                json!({ "MediaContainer": { "totalSize": 2, "Metadata": [
                    {"type": "season", "index": index, "ratingKey": key}
                ] } }),
            )
        }
        "/library/metadata/422/children" => {
            let start: u32 = query_param(request, "X-Plex-Container-Start")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let items: Vec<Value> = (start + 1..=start + 500)
                .take_while(|position| *position <= 600)
                .map(|position| {
                    json!({
                        "type": "episode",
                        "parentIndex": 2,
                        // 第 500 集有两条，分在两页。
                        "index": position - u32::from(position > 500),
                        "Media": [{"id": 1}]
                    })
                })
                .collect();
            MockResponse::json(
                200,
                json!({ "MediaContainer": { "totalSize": 600, "Metadata": items } }),
            )
        }
        _ => MockResponse::new(404),
    })
    .await;
    let media = client(MediaServerKind::Plex, &server.base_url());
    let season = MediaLibraryQuery::new("Plex Show", Some(2020), MediaType::Tv, "douban", "1");
    assert_eq!(
        media.library_episodes(&season, 2).await.expect("episodes"),
        (1..=599).collect::<Vec<u32>>()
    );
    let requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/library/metadata/422/children")
        .collect();
    assert_eq!(requests.len(), 2, "500 + 100 reaches totalSize");
    assert_eq!(
        query_param(&requests[1], "X-Plex-Container-Start").as_deref(),
        Some("500")
    );
}
