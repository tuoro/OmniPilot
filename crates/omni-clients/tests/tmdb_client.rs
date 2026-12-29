//! TmdbClient 对 mock HTTP 服务的集成测试。

mod support;

use omni_clients::{CircuitState, ClientError, TmdbClient, TmdbConfig};
use omni_core::MediaType;
use serde_json::json;
use support::{MockResponse, MockServer};

fn config(server: &MockServer) -> TmdbConfig {
    TmdbConfig {
        base_url: server.base_url(),
        api_key: Some("test-api-key".to_owned()),
        ..TmdbConfig::default()
    }
}

#[tokio::test]
async fn search_multi_sends_query_auth_language_and_filters_people() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(
            200,
            json!({
                "page": 2,
                "total_pages": 4,
                "total_results": 61,
                "results": [
                    {
                        "media_type": "movie",
                        "id": 550,
                        "title": "搏击俱乐部",
                        "original_title": "Fight Club",
                        "release_date": "1999-10-15",
                        "vote_average": 8.4
                    },
                    {
                        "media_type": "tv",
                        "id": 1396,
                        "name": "绝命毒师",
                        "original_name": "Breaking Bad",
                        "first_air_date": "2008-01-20"
                    },
                    {"media_type": "person", "id": 287, "name": "Brad Pitt"}
                ]
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;

    let client = TmdbClient::new(config(&server)).expect("tmdb client builds");
    let page = client
        .search_multi("搏击 俱乐部", 2)
        .await
        .expect("search succeeds");
    assert_eq!(page.page, 2);
    assert_eq!(page.total_pages, 4);
    assert_eq!(page.total_results, 61);
    assert_eq!(page.results.len(), 2, "person results are filtered out");
    assert_eq!(page.results[0].media_type, MediaType::Movie);
    assert_eq!(page.results[0].title, "搏击俱乐部");
    assert_eq!(page.results[0].tmdb_id, Some(550));
    assert_eq!(page.results[0].source, "tmdb");
    assert_eq!(page.results[1].media_type, MediaType::Tv);
    assert_eq!(page.results[1].year.as_deref(), Some("2008"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/search/multi");
    assert_eq!(request.query_param("query").as_deref(), Some("搏击 俱乐部"));
    assert_eq!(request.query_param("page").as_deref(), Some("2"));
    assert_eq!(request.query_param("language").as_deref(), Some("zh-CN"));
    assert_eq!(
        request.query_param("api_key").as_deref(),
        Some("test-api-key")
    );
    assert!(
        !request.headers.contains_key("authorization"),
        "api_key auth must not send an Authorization header"
    );
}

#[tokio::test]
async fn bearer_token_takes_precedence_over_api_key() {
    let server = MockServer::start(|request| {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer bearer-token")
        );
        assert!(
            !request.has_query_param("api_key"),
            "bearer auth must not also send api_key"
        );
        assert_eq!(request.query_param("language").as_deref(), Some("en-US"));
        match request.path.as_str() {
            "/search/movie" => MockResponse::json(
                200,
                json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 1,
                    "results": [
                        {"id": 550, "title": "Fight Club", "original_title": "Fight Club", "release_date": "1999-10-15"}
                    ]
                }),
            ),
            _ => MockResponse::text(404, "unexpected path"),
        }
    })
    .await;

    let client = TmdbClient::new(TmdbConfig {
        base_url: server.base_url(),
        api_key: Some("ignored-api-key".to_owned()),
        bearer_token: Some("bearer-token".to_owned()),
        language: "en-US".to_owned(),
        ..TmdbConfig::default()
    })
    .expect("tmdb client builds");
    let page = client
        .search_movie("Fight Club", 1)
        .await
        .expect("search succeeds");
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].media_type, MediaType::Movie);
    assert_eq!(server.paths(), ["/search/movie"]);
}

#[tokio::test]
async fn detail_and_season_endpoints_trim_trailing_slash() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/550" => MockResponse::json(
            200,
            json!({
                "id": 550,
                "title": "搏击俱乐部",
                "original_title": "Fight Club",
                "release_date": "1999-10-15",
                "overview": "简介",
                "poster_path": "/p.jpg",
                "backdrop_path": "/b.jpg",
                "vote_average": 8.4,
                "runtime": 139,
                "status": "Released",
                "tagline": "tagline",
                "imdb_id": "tt0137523",
                "genres": [{"id": 18, "name": "剧情"}]
            }),
        ),
        "/tv/1396" => MockResponse::json(
            200,
            json!({
                "id": 1396,
                "name": "绝命毒师",
                "original_name": "Breaking Bad",
                "first_air_date": "2008-01-20",
                "vote_average": 9.2,
                "number_of_seasons": 5,
                "number_of_episodes": 62,
                "seasons": [
                    {"id": 3572, "name": "第 1 季", "season_number": 1, "episode_count": 7, "air_date": "2008-01-20"}
                ]
            }),
        ),
        "/tv/1396/season/1" => MockResponse::json(
            200,
            json!({
                "id": 3572,
                "name": "第 1 季",
                "season_number": 1,
                "episodes": [
                    {"id": 62085, "episode_number": 1, "name": "试播集", "runtime": 58, "vote_average": 8.9, "season_number": 1}
                ]
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;

    let mut config = config(&server);
    config.base_url = format!("{}/", server.base_url());
    let client = TmdbClient::new(config).expect("tmdb client builds");

    let movie = client
        .movie_detail(550)
        .await
        .expect("movie detail succeeds");
    assert_eq!(movie.media_type, MediaType::Movie);
    assert_eq!(movie.tmdb_id, Some(550));
    assert_eq!(movie.runtime, Some(139));
    assert_eq!(movie.genres, ["剧情"]);
    assert_eq!(movie.imdb_id.as_deref(), Some("tt0137523"));

    let tv = client.tv_detail(1396).await.expect("tv detail succeeds");
    assert_eq!(tv.media_type, MediaType::Tv);
    assert_eq!(tv.number_of_seasons, Some(5));
    assert_eq!(tv.seasons.len(), 1);
    assert_eq!(tv.seasons[0].season_number, 1);

    let season = client
        .tv_season_detail(1396, 1)
        .await
        .expect("season detail succeeds");
    assert_eq!(season.season_number, 1);
    assert_eq!(season.episodes.len(), 1);
    assert_eq!(season.episodes[0].episode_number, Some(1));
    assert_eq!(season.episodes[0].name, "试播集");

    assert_eq!(
        server.paths(),
        ["/movie/550", "/tv/1396", "/tv/1396/season/1"]
    );
}

#[tokio::test]
async fn five_server_errors_open_the_circuit() {
    let server = MockServer::start(|_| MockResponse::text(500, "tmdb down")).await;
    let client = TmdbClient::new(config(&server)).expect("tmdb client builds");
    for _ in 0..5 {
        let error = client
            .search_multi("anything", 1)
            .await
            .expect_err("500 is an error");
        assert!(matches!(error, ClientError::Status { status: 500, .. }));
    }
    assert_eq!(client.circuit_state(), CircuitState::Open);
    let error = client
        .search_multi("anything", 1)
        .await
        .expect_err("open circuit rejects");
    assert!(matches!(error, ClientError::CircuitOpen(_)));
    assert_eq!(
        server.request_count(),
        5,
        "open circuit must not call network"
    );
}

#[tokio::test]
async fn not_found_responses_do_not_trip_the_circuit() {
    let server = MockServer::start(|_| MockResponse::text(404, "not found")).await;
    let client = TmdbClient::new(config(&server)).expect("tmdb client builds");
    for _ in 0..6 {
        let error = client.movie_detail(999).await.expect_err("404 is an error");
        assert!(error.is_not_found());
    }
    assert_eq!(
        client.circuit_state(),
        CircuitState::Closed,
        "4xx business misses must not count as provider failures"
    );
    assert_eq!(server.request_count(), 6);
}

#[tokio::test]
async fn missing_credentials_fail_without_network() {
    let client = TmdbClient::new(TmdbConfig {
        base_url: "http://127.0.0.1:1".to_owned(),
        ..TmdbConfig::default()
    })
    .expect("client builds without credentials");
    let error = client
        .search_multi("anything", 1)
        .await
        .expect_err("missing credentials is an error");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(client.circuit_state(), CircuitState::Closed);
}

#[tokio::test]
async fn tmdb_status_error_redacts_secret_crossing_truncation_boundary() {
    let secret = "TMDB-SECRET-0123456789ABCDEF";
    let body = format!("{} {} tail", "x".repeat(240), secret);
    let server = MockServer::start(move |_| MockResponse::text(500, &body)).await;
    let client = TmdbClient::new(TmdbConfig {
        base_url: server.base_url(),
        api_key: Some(secret.to_owned()),
        ..TmdbConfig::default()
    })
    .expect("client builds");
    let error = client
        .search_multi("Fight Club", 1)
        .await
        .expect_err("500 is an error");
    let display = error.to_string();
    let debug = format!("{error:?}");
    for text in [&display, &debug] {
        assert!(!text.contains(secret), "tmdb secret leaked: {text}");
        assert!(
            !text.contains("TMDB-SECRET"),
            "tmdb secret prefix leaked: {text}"
        );
        assert!(
            text.contains("[REDACTED]"),
            "tmdb error not redacted: {text}"
        );
    }
}
