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
                    "Id": "emby-identifiable-mock-1",
                    "Type": "Movie",
                    "ProductionYear": 2020,
                    "ProviderIds": { "Tmdb": "42" }
                })]
            } else {
                match query_param(request, "SearchTerm").as_deref() {
                    Some("Exact Movie") => vec![json!({
                        "Name": "exact   movie",
                        "Id": "emby-identifiable-mock-2",
                        "Type": "Movie",
                        "ProductionYear": 2020,
                        "ProviderIds": {}
                    })],
                    Some("Exact Show") => vec![json!({
                        "Name": "Exact Show",
                        "Id": "emby-identifiable-mock-3",
                        "Type": "Series",
                        "ProductionYear": 2019,
                        "ProviderIds": {}
                    })],
                    Some("Wrong Year") => vec![json!({
                        "Name": "Wrong Year",
                        "Id": "emby-identifiable-mock-4",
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
                "Id": "emby-identifiable-mock-1",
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
                        "ratingKey": "plex-hub-identified-1", "type": "movie", "title": "Plex Movie", "year": 2021, "guid": "plex://movie/abc"
                    }] },
                    { "type": "show", "Metadata": [{
                        "ratingKey": "plex-hub-identified-2", "type": "show", "title": "Plex Show", "year": 2020, "guid": "plex://show/xyz"
                    }] }
                ]),
                "Other" => json!([
                    { "type": "movie", "Metadata": [{
                        "ratingKey": "plex-hub-identified-3", "type": "movie", "title": "Other", "year": 2001, "guid": "com.plexapp.agents.themoviedb://77?lang=en"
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
        assert_eq!(query_param(&request, "Limit").as_deref(), Some("200"));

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
            MockResponse::json(200, json!({ "Items": items, "TotalRecordCount": 2 }))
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
    assert_eq!(
        requests.len(),
        3,
        "keeps paging until the server gives an empty page"
    );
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
        Some("200")
    );
    let season_children = requests
        .iter()
        .find(|request| request.path == "/library/metadata/422/children")
        .expect("season children request");
    assert_eq!(
        query_param(season_children, "X-Plex-Container-Size").as_deref(),
        Some("200")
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
    assert_eq!(
        episode_requests(&server),
        3,
        "500 and 100 items followed by the empty page"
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
async fn emby_episode_lookup_stops_on_empty_after_full_page() {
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
    assert_eq!(
        episode_requests(&server),
        2,
        "the empty page stops paging after a full page"
    );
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
    assert_eq!(episode_requests(&server), 13);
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
    assert_eq!(episode_requests(&server), 6);
    let starts: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.path == "/Shows/series-1/Episodes")
        .map(|request| query_param(&request, "StartIndex"))
        .collect();
    assert_eq!(
        starts,
        (0..6)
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
    assert_eq!(requests.len(), 3, "500 and 100 items then an empty page");
    assert_eq!(
        query_param(&requests[1], "X-Plex-Container-Start").as_deref(),
        Some("500")
    );
}

fn count_requests_on_path(server: &MockServer, path: &str) -> usize {
    server
        .requests()
        .iter()
        .filter(|request| request.path == path)
        .count()
}

fn emby_first_page_rows(request: &MockRequest, page_rows: Value) -> MockResponse {
    let response_rows = if query_param(request, "StartIndex").as_deref() == Some("0") {
        page_rows
    } else {
        json!([])
    };
    MockResponse::json(200, json!({"Items": response_rows}))
}

fn plex_first_page_rows(request: &MockRequest, metadata_rows: Value) -> MockResponse {
    let response_rows = if query_param(request, "X-Plex-Container-Start").as_deref() == Some("0") {
        metadata_rows
    } else {
        json!([])
    };
    MockResponse::json(200, json!({"MediaContainer": {"Metadata": response_rows}}))
}

#[tokio::test]
async fn emby_merges_matching_series_and_preserves_has_item() {
    let matching_catalog = json!({"Items": [
        {"Name": "Show", "Type": "Series", "ProductionYear": 2020},
        {"Id": "empty-series", "Name": "Show", "Type": "Series", "ProductionYear": 2020},
        {"Id": "full-series", "Name": "Show", "Type": "Series", "ProductionYear": 2020},
        {"Id": "full-series", "Name": "Show", "Type": "Series", "ProductionYear": 2020}
    ]});
    let full_series_rows = json!([
        {"Type": "Episode", "ParentIndexNumber": 3, "IndexNumber": 99},
        {"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 4, "IndexNumberEnd": 5},
        {"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 6}
    ]);
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/Items" => MockResponse::json(200, matching_catalog.clone()),
        "/Shows/empty-series/Episodes" => MockResponse::json(200, json!({"Items": []})),
        "/Shows/full-series/Episodes" => emby_first_page_rows(request, full_series_rows.clone()),
        _ => MockResponse::new(404),
    })
    .await;

    let media = client(MediaServerKind::Emby, &server.base_url());
    let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "tmdb", "323");
    let merged_episodes = media
        .library_episodes(&query, 2)
        .await
        .expect("query episodes of all matching series");
    assert_eq!(merged_episodes, vec![4, 5, 6]);
    assert!(
        media
            .has_item(&query)
            .await
            .expect("has_item uses shared matching query")
    );
    assert_eq!(
        count_requests_on_path(&server, "/Shows/empty-series/Episodes"),
        1
    );
    assert_eq!(
        count_requests_on_path(&server, "/Shows/full-series/Episodes"),
        2
    );
    assert_eq!(count_requests_on_path(&server, "/Shows//Episodes"), 0);
}

#[tokio::test]
async fn emby_library_matching_prefers_tmdb_id_and_rejects_other_ids() {
    struct Case {
        name: &'static str,
        source: &'static str,
        provider: Vec<Value>,
        title: Vec<Value>,
        episodes: &'static [u32],
    }
    let target = json!({"Id": "target", "Name": "Show", "Type": "Series", "ProductionYear": 2020, "ProviderIds": {"Tmdb": "323"}});
    let target_4k = json!({"Id": "target-4k", "Name": "Show", "Type": "Series", "ProductionYear": 2020, "ProviderIds": {"Tmdb": "323"}});
    let same_title = json!({"Id": "same-title", "Name": "Show", "Type": "Series", "ProductionYear": 2020, "ProviderIds": {}});
    let other = json!({"Id": "other", "Name": "Show", "Type": "Series", "ProductionYear": 2020, "ProviderIds": {"Tmdb": "999"}});
    let blank_tmdb = json!({"Id": "blank-tmdb", "Name": "Show", "Type": "Series", "ProductionYear": 2020, "ProviderIds": {"Tmdb": "", "tmdb": "   "}});
    let cases = [
        Case {
            name: "provider query mixes id and title matches",
            source: "tmdb",
            provider: vec![target.clone(), same_title.clone(), other.clone()],
            title: vec![],
            episodes: &[1],
        },
        Case {
            name: "title search mixes id and title matches",
            source: "tmdb",
            provider: vec![],
            title: vec![target.clone(), same_title.clone(), other.clone()],
            episodes: &[1],
        },
        Case {
            name: "title search rejects another id",
            source: "tmdb",
            provider: vec![],
            title: vec![other.clone()],
            episodes: &[],
        },
        Case {
            name: "provider query title-only match does not hide the target",
            source: "tmdb",
            provider: vec![same_title.clone()],
            title: vec![target.clone()],
            episodes: &[1],
        },
        Case {
            name: "two libraries with the same id merge",
            source: "tmdb",
            provider: vec![target.clone(), target_4k.clone()],
            title: vec![],
            episodes: &[1, 2],
        },
        Case {
            name: "other sources match by title whatever the id",
            source: "douban",
            provider: vec![],
            title: vec![other.clone()],
            episodes: &[9],
        },
        Case {
            name: "blank tmdb ids match by title",
            source: "tmdb",
            provider: vec![],
            title: vec![blank_tmdb.clone()],
            episodes: &[7],
        },
    ];
    for case in cases {
        let provider = case.provider.clone();
        let title = case.title.clone();
        let server = MockServer::start(move |request| match request.path.as_str() {
            "/Items" => {
                let items = if query_param(request, "AnyProviderIdEquals").is_some() {
                    provider.clone()
                } else {
                    title.clone()
                };
                emby_items(request, items)
            }
            "/Shows/target/Episodes" => emby_first_page_rows(
                request,
                json!([{"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 1}]),
            ),
            "/Shows/target-4k/Episodes" => emby_first_page_rows(
                request,
                json!([{"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 2}]),
            ),
            "/Shows/same-title/Episodes" => emby_first_page_rows(
                request,
                json!([{"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 8}]),
            ),
            "/Shows/other/Episodes" => emby_first_page_rows(
                request,
                json!([{"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 9}]),
            ),
            "/Shows/blank-tmdb/Episodes" => emby_first_page_rows(
                request,
                json!([{"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 7}]),
            ),
            _ => MockResponse::new(404),
        })
        .await;
        let media = client(MediaServerKind::Emby, &server.base_url());
        let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, case.source, "323");
        assert_eq!(
            media.library_episodes(&query, 2).await.expect(case.name),
            case.episodes,
            "{}",
            case.name
        );
        assert_eq!(
            media.has_item(&query).await.expect(case.name),
            !case.episodes.is_empty(),
            "{}",
            case.name
        );
    }
}

#[tokio::test]
async fn emby_fails_when_a_later_matching_series_cannot_be_read() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/Items" => MockResponse::json(
            200,
            json!({"Items": [
                {"Id": "series-1", "Name": "Show", "Type": "Series", "ProductionYear": 2020},
                {"Id": "series-2", "Name": "Show", "Type": "Series", "ProductionYear": 2020}
            ]}),
        ),
        "/Shows/series-1/Episodes" => emby_first_page_rows(
            request,
            json!([{"Type": "Episode", "ParentIndexNumber": 2, "IndexNumber": 1}]),
        ),
        _ => MockResponse::new(500),
    })
    .await;
    let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    client(MediaServerKind::Emby, &server.base_url())
        .library_episodes(&query, 2)
        .await
        .expect_err("episodes of only the first series are a partial result");
    assert_eq!(
        count_requests_on_path(&server, "/Shows/series-1/Episodes"),
        2,
        "the first series was read completely"
    );
}

async fn start_plex_candidate_libraries_server(use_hub_search: bool) -> MockServer {
    let first_matching_seasons =
        json!([{"type": "season", "index": 9, "ratingKey": "other-season"}]);
    let target_season_rows = json!([{"type": "season", "index": 2, "ratingKey": "target-season"}]);
    let valid_episode_rows = json!([
        {"type": "episode", "parentIndex": 2, "index": 5},
        {"type": "episode", "parentIndex": 2, "index": 6},
        {"type": "episode", "parentIndex": 2, "index": 5}
    ]);
    MockServer::start(move |request| match request.path.as_str() {
        "/library/all" if use_hub_search => MockResponse::new(404),
        "/library/all" => MockResponse::json(
            200,
            json!({"MediaContainer": {"Metadata": [
                matching_plex_show("library-11"), matching_plex_show("library-12"),
                matching_plex_show("library-12")
            ]}}),
        ),
        "/hubs/search" if use_hub_search => MockResponse::json(
            200,
            json!({"MediaContainer": {"Hub": [
                {"Metadata": [matching_plex_show("library-11"), matching_plex_show("library-12")]}
            ]}}),
        ),
        "/library/metadata/library-11/children" => {
            plex_first_page_rows(request, first_matching_seasons.clone())
        }
        "/library/metadata/library-12/children" => {
            plex_first_page_rows(request, target_season_rows.clone())
        }
        "/library/metadata/target-season/children" => {
            plex_first_page_rows(request, valid_episode_rows.clone())
        }
        _ => MockResponse::new(404),
    })
    .await
}

fn matching_plex_show(rating_key: &str) -> Value {
    json!({"type": "show", "title": "Show", "year": 2020, "ratingKey": rating_key})
}

#[tokio::test]
async fn plex_merges_shows_and_keeps_hub_search_for_episodes_and_has_item() {
    let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    for use_hub_search in [false, true] {
        let server = start_plex_candidate_libraries_server(use_hub_search).await;
        let media = client(MediaServerKind::Plex, &server.base_url());
        let episodes = media
            .library_episodes(&query, 2)
            .await
            .expect("query episodes across matching shows");
        assert_eq!(episodes, vec![5, 6], "use_hub_search={use_hub_search}");
        assert!(
            media
                .has_item(&query)
                .await
                .expect("has_item still uses Plex hub fallback")
        );
        assert_eq!(
            count_requests_on_path(&server, "/library/metadata/other-season/children"),
            0,
            "season 2 lookup must not fetch episodes from the non-target season"
        );
        let expected_search_calls = if use_hub_search { 2 } else { 0 };
        assert_eq!(
            count_requests_on_path(&server, "/hubs/search"),
            expected_search_calls
        );
        assert_eq!(
            count_requests_on_path(&server, "/library/metadata/library-12/children"),
            2,
            "duplicate show keys/query entries page the matching library once"
        );
    }
}

#[tokio::test]
async fn plex_library_matching_prefers_tmdb_id_and_rejects_other_ids() {
    struct Case {
        name: &'static str,
        library: Vec<Value>,
        hub: Vec<Value>,
        episodes: &'static [u32],
        hub_calls: usize,
    }
    let target = json!({"type": "show", "title": "Show", "year": 2020, "ratingKey": "target", "guid": "plex://show/target", "Guid": [{"id": "tmdb://323"}]});
    let target_4k = json!({"type": "show", "title": "Show", "year": 2020, "ratingKey": "target-4k", "guid": "plex://show/target-4k", "Guid": [{"id": "tmdb://323"}]});
    let same_title = json!({"type": "show", "title": "Show", "year": 2020, "ratingKey": "same-title", "guid": "plex://show/same-title"});
    let other = json!({"type": "show", "title": "Show", "year": 2020, "ratingKey": "other", "guid": "plex://show/other", "Guid": [{"id": "tmdb://999"}]});
    let blank_tmdb = json!({"type": "show", "title": "Show", "year": 2020, "ratingKey": "blank-tmdb", "guid": "tmdb://", "Guid": [{"id": "tmdb://   "}]});
    let cases = [
        Case {
            name: "library search mixes id and title matches",
            library: vec![target.clone(), same_title.clone(), other.clone()],
            hub: vec![],
            episodes: &[1],
            hub_calls: 0,
        },
        Case {
            name: "hubs search mixes id and title matches",
            library: vec![],
            hub: vec![target.clone(), same_title.clone(), other.clone()],
            episodes: &[1],
            hub_calls: 2,
        },
        Case {
            name: "hubs search rejects another id",
            library: vec![],
            hub: vec![other.clone()],
            episodes: &[],
            hub_calls: 2,
        },
        Case {
            name: "library title match stops before hubs",
            library: vec![same_title.clone()],
            hub: vec![target.clone()],
            episodes: &[8],
            hub_calls: 0,
        },
        Case {
            name: "two libraries with the same id merge",
            library: vec![target.clone(), target_4k.clone()],
            hub: vec![],
            episodes: &[1, 2],
            hub_calls: 0,
        },
        Case {
            name: "blank tmdb ids match by title",
            library: vec![blank_tmdb.clone()],
            hub: vec![],
            episodes: &[7],
            hub_calls: 0,
        },
    ];
    for case in cases {
        let library = case.library.clone();
        let hub = case.hub.clone();
        let server = MockServer::start(move |request| {
            if request.path == "/library/all" {
                return MockResponse::json(
                    200,
                    json!({"MediaContainer": {"Metadata": library.clone()}}),
                );
            }
            if request.path == "/hubs/search" {
                return MockResponse::json(
                    200,
                    json!({"MediaContainer": {"Hub": [{"Metadata": hub.clone()}]}}),
                );
            }
            if let Some(key) = request
                .path
                .strip_prefix("/library/metadata/")
                .and_then(|path| path.strip_suffix("/children"))
            {
                if let Some(show) = key.strip_suffix("-season") {
                    let index = match show {
                        "target" => 1,
                        "target-4k" => 2,
                        "same-title" => 8,
                        "other" => 9,
                        "blank-tmdb" => 7,
                        _ => 0,
                    };
                    return plex_first_page_rows(
                        request,
                        json!([{"type": "episode", "parentIndex": 2, "index": index}]),
                    );
                }
                return plex_first_page_rows(
                    request,
                    json!([{"type": "season", "index": 2, "ratingKey": format!("{key}-season")}]),
                );
            }
            MockResponse::new(404)
        })
        .await;
        let media = client(MediaServerKind::Plex, &server.base_url());
        let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "tmdb", "323");
        assert_eq!(
            media.library_episodes(&query, 2).await.expect(case.name),
            case.episodes,
            "{}",
            case.name
        );
        assert_eq!(
            media.has_item(&query).await.expect(case.name),
            !case.episodes.is_empty(),
            "{}",
            case.name
        );
        assert_eq!(
            count_requests_on_path(&server, "/hubs/search"),
            case.hub_calls,
            "{}",
            case.name
        );
        for request in server.requests() {
            if matches!(request.path.as_str(), "/library/all" | "/hubs/search") {
                assert_eq!(
                    query_param(&request, "includeGuids").as_deref(),
                    Some("1"),
                    "{}: {} must request Guids",
                    case.name,
                    request.path
                );
            }
        }
    }
}

async fn plex_fixed_routes_server(
    library_items: Value,
    search_response: Value,
    show_season_rows: Value,
    episode_list_response: Value,
) -> MockServer {
    MockServer::start(move |request| match request.path.as_str() {
        "/library/all" => MockResponse::json(
            200,
            json!({"MediaContainer": {"Metadata": library_items.clone()}}),
        ),
        "/hubs/search" => MockResponse::json(200, search_response.clone()),
        "/library/metadata/42/children" => {
            let rows = if query_param(request, "X-Plex-Container-Start").as_deref() == Some("0") {
                show_season_rows.clone()
            } else {
                json!([])
            };
            MockResponse::json(200, json!({"MediaContainer": {"Metadata": rows}}))
        }
        "/library/metadata/421/children" => MockResponse::json(200, episode_list_response.clone()),
        _ => MockResponse::new(404),
    })
    .await
}

#[tokio::test]
async fn plex_search_episode_list_and_true_empty_season_media_containers() {
    let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");

    // 1) 搜索结果（/hubs/search 回退响应）缺 MediaContainer：判存拒绝失败而不是 false。
    let search_server =
        plex_fixed_routes_server(json!([]), json!({"proxy": true}), json!([]), json!({})).await;
    let search_client = client(MediaServerKind::Plex, &search_server.base_url());
    let search_error = search_client
        .has_item(&query)
        .await
        .expect_err("hub search response without MediaContainer must fail");
    assert!(matches!(search_error, ClientError::InvalidResponse(_)));
    assert_eq!(count_requests_on_path(&search_server, "/hubs/search"), 1);

    // 2) 分集列表（episodes children）缺 MediaContainer：不能当空分集处理。
    let show_rows_for_2_and_3 =
        json!([{"type": "show", "title": "Show", "year": 2020, "ratingKey": "42"}]);
    let target_season_rows = json!([{"type": "season", "index": 2, "ratingKey": "421"}]);
    let misleading_episode_server = plex_fixed_routes_server(
        show_rows_for_2_and_3.clone(),
        Value::Null,
        target_season_rows.clone(),
        json!({}),
    )
    .await;
    let episode_error = client(MediaServerKind::Plex, &misleading_episode_server.base_url())
        .library_episodes(&query, 2)
        .await
        .expect_err("episode list response without MediaContainer must fail");
    assert!(matches!(episode_error, ClientError::InvalidResponse(_)));

    // 3) 真正空季：分集响应带有正常 MediaContainer 但省略 Metadata 字段，正常返回空集列表。
    let empty_season_server = plex_fixed_routes_server(
        show_rows_for_2_and_3,
        Value::Null,
        target_season_rows,
        json!({"MediaContainer": {"size": 0}}),
    )
    .await;
    let real_empty = client(MediaServerKind::Plex, &empty_season_server.base_url())
        .library_episodes(&query, 2)
        .await
        .expect("real empty season must not be treated as protocol error");
    assert_eq!(real_empty, Vec::<u32>::new());
}

#[tokio::test]
async fn plex_non_array_metadata_is_a_protocol_error() {
    let query = MediaLibraryQuery::new("Show", Some(2020), MediaType::Tv, "douban", "1");
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/library/all" => {
            let title = query_param(request, "title").unwrap_or_default();
            if title == "BadTop" {
                MockResponse::json(200, json!({"MediaContainer": {"Metadata": "not-an-array"}}))
            } else if title == "BadHub" {
                MockResponse::json(200, json!({"MediaContainer": {"Metadata": []}}))
            } else {
                MockResponse::json(
                    200,
                    json!({"MediaContainer": {"Metadata": [{
                        "type": "show", "title": "Show", "year": 2020, "ratingKey": "42"
                    }]}}),
                )
            }
        }
        "/hubs/search" => MockResponse::json(
            200,
            json!({"MediaContainer": {"Hub": [{"Metadata": {"not": "an-array"}}]}}),
        ),
        "/library/metadata/42/children" => {
            MockResponse::json(200, json!({"MediaContainer": {"Metadata": 7}}))
        }
        _ => MockResponse::new(404),
    })
    .await;
    let client = client(MediaServerKind::Plex, &server.base_url());
    for title in ["BadTop", "BadHub"] {
        let query = MediaLibraryQuery::new(title, Some(2020), MediaType::Tv, "douban", "1");
        let error = client
            .has_item(&query)
            .await
            .expect_err("present non-array Metadata must not be treated as empty");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{error:?}"
        );
    }
    let error = client
        .library_episodes(&query, 2)
        .await
        .expect_err("children with non-array Metadata must fail");
    assert!(
        matches!(error, ClientError::InvalidResponse(_)),
        "{error:?}"
    );
}
