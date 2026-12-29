//! DoubanClient 对 mock HTTP 服务的集成测试。

mod support;

use omni_clients::{ClientError, DoubanClient, DoubanConfig};
use omni_core::MediaType;
use serde_json::json;
use support::{MockResponse, MockServer};

fn config(server: &MockServer) -> DoubanConfig {
    DoubanConfig {
        base_url: server.base_url(),
        enabled: true,
        ..DoubanConfig::default()
    }
}

#[tokio::test]
async fn search_movie_sends_paging_params_and_parses_dirty_json() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/movie" => MockResponse::json(
            200,
            json!({
                "start": 20,
                "count": 10,
                "total": 37,
                "subjects": [
                    {
                        "id": 1292052,
                        "title": "肖申克的救赎",
                        "original_title": "The Shawshank Redemption",
                        "year": "1994",
                        "rating": {"average": 9.7},
                        "images": {"large": "https://img/large.jpg"},
                        "card_subtitle": "1994 / 美国 / 剧情 犯罪",
                        "type": "movie"
                    },
                    {
                        "id": "42",
                        "name": "无间道",
                        "pubdate": "2002-12-12",
                        "rating": {"value": "9.3"},
                        "pic": {"normal": "https://img/n.jpg", "large": "https://img/l.jpg"},
                        "cover": {"url": "https://img/cover.jpg"},
                        "type": "movie"
                    },
                    null,
                    "garbage",
                    {"id": null, "title": null, "rating": [], "images": []}
                ]
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;

    let client = DoubanClient::new(config(&server)).expect("douban client builds");
    let page = client
        .search_movie("三体", 20, 10)
        .await
        .expect("search succeeds");
    assert_eq!(page.page, 3, "page derives from start / count + 1");
    assert_eq!(page.total_results, 37);
    assert_eq!(page.total_pages, 4);
    assert_eq!(page.results.len(), 3);
    assert_eq!(page.results[0].source, "douban");
    assert_eq!(page.results[0].douban_id.as_deref(), Some("1292052"));
    assert_eq!(page.results[0].title, "肖申克的救赎");
    assert_eq!(page.results[0].vote_average, Some(9.7));
    assert_eq!(page.results[1].douban_id.as_deref(), Some("42"));
    assert_eq!(
        page.results[1].poster_path.as_deref(),
        Some("https://img/l.jpg")
    );
    assert_eq!(
        page.results[1].backdrop_path.as_deref(),
        Some("https://img/cover.jpg")
    );
    assert_eq!(page.results[2].title, "");
    assert_eq!(page.results[2].douban_id, None);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/search/movie");
    assert_eq!(request.query_param("q").as_deref(), Some("三体"));
    assert_eq!(request.query_param("start").as_deref(), Some("20"));
    assert_eq!(request.query_param("count").as_deref(), Some("10"));
    assert!(request.headers.contains_key("user-agent"));
    assert!(request.headers.contains_key("referer"));
}

#[tokio::test]
async fn detail_falls_back_to_tv_on_movie_404() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/12345" => MockResponse::text(404, "not found"),
        "/tv/12345" => MockResponse::json(
            200,
            json!({
                "id": "12345",
                "title": "某剧",
                "original_title": "Some Show",
                "year": "2024",
                "intro": "剧情简介",
                "rating": {"value": 8.5},
                "episodes_count": 12,
                "genres": ["剧情"],
                "cover": {"url": "https://img/cover.jpg"},
                "pic": {"large": "https://img/pic.jpg"}
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;

    let client = DoubanClient::new(config(&server)).expect("douban client builds");
    let info = client
        .detail("12345", Some("电影"))
        .await
        .expect("tv fallback succeeds");
    assert_eq!(info.media_type, MediaType::Tv);
    assert_eq!(info.title, "某剧");
    assert_eq!(info.douban_id.as_deref(), Some("12345"));
    assert_eq!(info.number_of_episodes, Some(12));
    assert_eq!(info.poster_path.as_deref(), Some("https://img/pic.jpg"));
    assert_eq!(info.backdrop_path.as_deref(), Some("https://img/cover.jpg"));
    assert_eq!(server.paths(), ["/movie/12345", "/tv/12345"]);
}

#[tokio::test]
async fn detail_falls_back_to_movie_on_empty_tv_payload() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tv/777" => MockResponse::json(200, json!({"msg": "no such tv", "code": 1001})),
        "/movie/777" => MockResponse::json(
            200,
            json!({"id": "777", "title": "某电影", "year": "2001", "rating": {"value": 7.2}}),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;

    let client = DoubanClient::new(config(&server)).expect("douban client builds");
    let info = client
        .detail("777", Some("电视剧"))
        .await
        .expect("movie fallback succeeds");
    assert_eq!(info.media_type, MediaType::Movie);
    assert_eq!(info.title, "某电影");
    assert_eq!(server.paths(), ["/tv/777", "/movie/777"]);
}

#[tokio::test]
async fn detail_prefers_tv_for_tv_hint_without_fallback() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tv/888" => MockResponse::json(
            200,
            json!({"id": "888", "title": "直接命中", "year": "2020"}),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let client = DoubanClient::new(config(&server)).expect("douban client builds");
    let info = client
        .detail("888", Some("电视剧"))
        .await
        .expect("tv detail");
    assert_eq!(info.title, "直接命中");
    assert_eq!(server.paths(), ["/tv/888"]);
}

#[tokio::test]
async fn search_accepts_items_and_data_arrays_over_http() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/movie" => {
            if request.query_param("q").as_deref() == Some("items") {
                MockResponse::json(200, json!({"items": [{"id": 1, "title": "A"}]}))
            } else {
                MockResponse::json(
                    200,
                    json!({"data": [{"id": 2, "title": "B", "type": "tv", "episodes_count": 3}]}),
                )
            }
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let client = DoubanClient::new(config(&server)).expect("douban client builds");
    let items_page = client
        .search_movie("items", 0, 20)
        .await
        .expect("search succeeds");
    assert_eq!(items_page.results.len(), 1);
    let data_page = client
        .search_movie("data", 0, 20)
        .await
        .expect("search succeeds");
    assert_eq!(data_page.results.len(), 1);
    assert_eq!(data_page.results[0].media_type, MediaType::Tv);
    assert_eq!(data_page.results[0].number_of_episodes, Some(3));
}

#[tokio::test]
async fn disabled_client_refuses_requests_without_network() {
    let server = MockServer::start(|_| MockResponse::text(500, "should not be called")).await;
    let client = DoubanClient::new(DoubanConfig {
        base_url: server.base_url(),
        enabled: false,
        ..DoubanConfig::default()
    })
    .expect("client builds while disabled");
    assert!(!client.is_enabled());
    let error = client
        .search_movie("三体", 0, 20)
        .await
        .expect_err("disabled client errors");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(server.request_count(), 0);
}
