//! MediaScraper 缓存、SingleFlight、降级与热更新集成测试。

mod support;

use std::time::Duration;

use omni_clients::{ClientError, DoubanConfig, MediaScraper, ScraperConfig, TmdbConfig};
use omni_core::MediaType;
use serde_json::json;
use support::{MockResponse, MockServer, test_repo};

fn tmdb_config(server: &MockServer) -> TmdbConfig {
    TmdbConfig {
        base_url: server.base_url(),
        api_key: Some("test-key".to_owned()),
        ..TmdbConfig::default()
    }
}

fn tmdb_only(server: &MockServer, ttl: Duration) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(tmdb_config(server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: ttl,
        l2_max_entries: 64,
        ..ScraperConfig::default()
    }
}

fn tmdb_and_douban(server: &MockServer, ttl: Duration) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(tmdb_config(server)),
        douban: DoubanConfig {
            base_url: server.base_url(),
            enabled: true,
            ..DoubanConfig::default()
        },
        cache_ttl: ttl,
        l2_max_entries: 64,
        ..ScraperConfig::default()
    }
}

fn tmdb_search_payload() -> serde_json::Value {
    json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 2,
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
            }
        ]
    })
}

fn tmdb_detail_payload() -> serde_json::Value {
    json!({
        "id": 550,
        "title": "搏击俱乐部",
        "original_title": "Fight Club",
        "release_date": "1999-10-15",
        "runtime": 139,
        "genres": [{"name": "剧情"}]
    })
}

fn tv_detail_payload() -> serde_json::Value {
    json!({
        "id": 1396,
        "name": "绝命毒师",
        "original_name": "Breaking Bad",
        "first_air_date": "2008-01-20",
        "number_of_seasons": 5,
        "number_of_episodes": 62,
        "seasons": [
            {"id": 3572, "name": "第 1 季", "season_number": 1, "episode_count": 7}
        ]
    })
}

fn season_detail_payload() -> serde_json::Value {
    json!({
        "id": 3572,
        "name": "第 1 季",
        "season_number": 1,
        "episodes": [
            {"id": 62085, "episode_number": 1, "name": "试播集", "runtime": 58, "vote_average": 8.9}
        ]
    })
}

fn douban_search_payload() -> serde_json::Value {
    json!({
        "total": 1,
        "subjects": [
            {"id": "123", "title": "三体", "year": "2023", "rating": {"value": 8.7}}
        ]
    })
}

#[tokio::test]
async fn l1_hit_skips_network_and_count_slices_cached_page() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("l1-hit").await;
    let scraper = MediaScraper::new(tmdb_only(&server, Duration::from_secs(60)), repo.clone())
        .expect("scraper builds");

    let first = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds");
    assert_eq!(first.results.len(), 2);
    assert_eq!(first.results[0].title, "搏击俱乐部");
    assert_eq!(first.results[0].source, "tmdb");

    let second = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds from cache");
    assert_eq!(first, second);
    assert_eq!(server.request_count(), 1, "second call must hit L1");

    let sliced = scraper
        .search("Fight Club", None, 1, 1)
        .await
        .expect("search succeeds from cache");
    assert_eq!(sliced.results.len(), 1, "count slices cached results");
    assert_eq!(server.request_count(), 1, "slicing must not refetch");
    assert_eq!(repo.count().await.expect("count is queryable"), 1);
}

#[tokio::test]
async fn restart_reads_l2_cache_without_network() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("l2-restart").await;

    let scraper = MediaScraper::new(tmdb_only(&server, Duration::from_secs(60)), repo.clone())
        .expect("scraper builds");
    let first = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds");
    assert_eq!(server.request_count(), 1);
    drop(scraper);

    let restarted = MediaScraper::new(tmdb_only(&server, Duration::from_secs(60)), repo.clone())
        .expect("scraper rebuilds");
    let second = restarted
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds from L2");
    assert_eq!(first, second);
    assert_eq!(
        server.request_count(),
        1,
        "restart must hit L2 without network"
    );
}

#[tokio::test]
async fn expired_l2_entry_triggers_refetch() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("l2-expiry").await;
    let ttl = Duration::from_secs(1);

    let scraper = MediaScraper::new(tmdb_only(&server, ttl), repo.clone()).expect("scraper builds");
    scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds");
    assert_eq!(server.request_count(), 1);

    tokio::time::sleep(Duration::from_millis(1200)).await;

    let restarted = MediaScraper::new(tmdb_only(&server, ttl), repo.clone())
        .expect("scraper rebuilds with empty L1");
    let page = restarted
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds after expiry");
    assert_eq!(page.results.len(), 2);
    assert_eq!(
        server.request_count(),
        2,
        "expired L2 entry must be refetched"
    );
}

#[tokio::test]
async fn thirty_two_concurrent_searches_hit_network_once() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => {
            MockResponse::json(200, tmdb_search_payload()).delay(Duration::from_millis(80))
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("concurrent").await;
    let scraper = MediaScraper::new(tmdb_only(&server, Duration::from_secs(60)), repo)
        .expect("scraper builds");

    let mut handles = Vec::new();
    for _ in 0..32 {
        let scraper = scraper.clone();
        handles.push(tokio::spawn(async move {
            scraper.search("Fight Club", None, 1, 8).await
        }));
    }
    for handle in handles {
        let page = handle
            .await
            .expect("task joins")
            .expect("concurrent search succeeds");
        assert_eq!(page.results.len(), 2);
    }
    assert_eq!(
        server.request_count(),
        1,
        "singleflight must coalesce 32 same-key searches"
    );
}

#[tokio::test]
async fn tmdb_error_falls_back_to_douban() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::text(500, "tmdb down"),
        "/search/movie" => MockResponse::json(200, douban_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("fallback-error").await;
    let scraper = MediaScraper::new(tmdb_and_douban(&server, Duration::from_secs(60)), repo)
        .expect("scraper builds");

    let page = scraper
        .search("三体", None, 1, 8)
        .await
        .expect("douban fallback succeeds");
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].source, "douban");
    assert_eq!(page.results[0].title, "三体");
    assert_eq!(page.results[0].douban_id.as_deref(), Some("123"));
    assert_eq!(server.paths(), ["/search/multi", "/search/movie"]);
}

#[tokio::test]
async fn tmdb_empty_results_fall_back_to_douban() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(
            200,
            json!({"page": 1, "total_pages": 0, "total_results": 0, "results": []}),
        ),
        "/search/movie" => MockResponse::json(200, douban_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("fallback-empty").await;
    let scraper = MediaScraper::new(tmdb_and_douban(&server, Duration::from_secs(60)), repo)
        .expect("scraper builds");

    let page = scraper
        .search("三体", None, 1, 8)
        .await
        .expect("douban fallback succeeds");
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].source, "douban");
    assert_eq!(server.paths(), ["/search/multi", "/search/movie"]);
}

#[tokio::test]
async fn both_providers_failing_returns_error() {
    let server = MockServer::start(|_| MockResponse::text(500, "everything down")).await;
    let (repo, _dir) = test_repo("both-fail").await;
    let scraper = MediaScraper::new(tmdb_and_douban(&server, Duration::from_secs(60)), repo)
        .expect("scraper builds");
    let error = scraper
        .search("三体", None, 1, 8)
        .await
        .expect_err("both providers fail");
    assert!(
        matches!(error, ClientError::ProvidersFailed(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(server.paths(), ["/search/multi", "/search/movie"]);
}

#[tokio::test]
async fn no_configured_provider_returns_no_provider_without_network() {
    let server = MockServer::start(|_| MockResponse::text(500, "should not be called")).await;
    let (repo, _dir) = test_repo("no-provider").await;
    let config = ScraperConfig {
        tmdb: None,
        douban: DoubanConfig {
            base_url: server.base_url(),
            enabled: false,
            ..DoubanConfig::default()
        },
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo).expect("scraper builds with disabled douban");
    assert!(!scraper.has_tmdb());
    assert!(!scraper.has_douban());
    let error = scraper
        .search("三体", None, 1, 8)
        .await
        .expect_err("no provider is an error");
    assert!(matches!(error, ClientError::NoProvider));
    assert_eq!(
        server.request_count(),
        0,
        "disabled douban must not be called"
    );
}

#[tokio::test]
async fn update_config_hot_reloads_tmdb_and_keeps_old_config_on_invalid_url() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("hot-reload").await;
    let scraper = MediaScraper::new(
        ScraperConfig {
            douban: DoubanConfig {
                enabled: false,
                ..DoubanConfig::default()
            },
            ..ScraperConfig::default()
        },
        repo,
    )
    .expect("scraper builds without providers");
    assert!(!scraper.has_tmdb());

    scraper.update_config(tmdb_only(&server, Duration::from_secs(60)));
    assert!(scraper.has_tmdb());
    assert!(!scraper.has_douban());
    let page = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search works after hot reload");
    assert_eq!(page.results.len(), 2);
    assert_eq!(server.request_count(), 1);

    // 非法 base_url 的更新被拒绝，旧配置继续生效。
    scraper.update_config(ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: "not a url".to_owned(),
            api_key: Some("bad".to_owned()),
            ..TmdbConfig::default()
        }),
        ..ScraperConfig::default()
    });
    assert!(scraper.has_tmdb(), "invalid update keeps previous state");
    let page = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("old config still works");
    assert_eq!(page.results.len(), 2);
}

#[tokio::test]
async fn detail_seasons_and_episodes_are_cached() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/550" => MockResponse::json(200, tmdb_detail_payload()),
        "/tv/1396" => MockResponse::json(200, tv_detail_payload()),
        "/tv/1396/season/1" => MockResponse::json(200, season_detail_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("detail-cache").await;
    let scraper = MediaScraper::new(tmdb_only(&server, Duration::from_secs(60)), repo)
        .expect("scraper builds");

    let info = scraper
        .detail("tmdb", "550", Some("电影"))
        .await
        .expect("tmdb detail succeeds");
    assert_eq!(info.tmdb_id, Some(550));
    assert_eq!(info.title, "搏击俱乐部");
    assert_eq!(info.runtime, Some(139));

    let again = scraper
        .detail("themoviedb", "550", None)
        .await
        .expect("alias source hits cache");
    assert_eq!(again.tmdb_id, Some(550));
    assert_eq!(server.request_count(), 1, "detail is cached");

    let invalid = scraper
        .detail("tmdb", "not-a-number", None)
        .await
        .expect_err("non numeric tmdb id is rejected");
    assert!(matches!(invalid, ClientError::Config(_)));
    let unknown = scraper
        .detail("imdb", "tt0137523", None)
        .await
        .expect_err("unknown source is rejected");
    assert!(matches!(unknown, ClientError::Config(_)));

    let seasons = scraper.tmdb_seasons(1396).await.expect("seasons load");
    assert_eq!(seasons.len(), 1);
    assert_eq!(seasons[0].name, "第 1 季");
    let seasons_again = scraper
        .tmdb_seasons(1396)
        .await
        .expect("seasons load cached");
    assert_eq!(seasons, seasons_again);
    assert_eq!(server.request_count(), 2, "tv_detail is cached");

    let episodes = scraper
        .tmdb_season_episodes(1396, 1)
        .await
        .expect("episodes load");
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].episode_number, Some(1));
    let episodes_again = scraper
        .tmdb_season_episodes(1396, 1)
        .await
        .expect("episodes load cached");
    assert_eq!(episodes, episodes_again);
    assert_eq!(server.request_count(), 3, "season detail is cached");
    assert_eq!(
        server.paths(),
        ["/movie/550", "/tv/1396", "/tv/1396/season/1"]
    );
}

#[tokio::test]
async fn tmdb_detail_unknown_type_falls_back_from_movie_404_to_tv() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/1396" => MockResponse::text(404, "no movie"),
        "/tv/1396" => MockResponse::json(200, tv_detail_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("detail-fallback").await;
    let scraper = MediaScraper::new(tmdb_only(&server, Duration::from_secs(60)), repo)
        .expect("scraper builds");
    let info = scraper
        .detail("tmdb", "1396", None)
        .await
        .expect("falls back to tv detail");
    assert_eq!(info.media_type, MediaType::Tv);
    assert_eq!(server.paths(), ["/movie/1396", "/tv/1396"]);
}

#[tokio::test]
async fn douban_detail_is_cached_with_type_hint_in_key() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tv/12345" => MockResponse::json(
            200,
            json!({"id": "12345", "title": "某剧", "year": "2024", "episodes_count": 12}),
        ),
        "/movie/12345" => MockResponse::json(
            200,
            json!({"id": "12345", "title": "某电影", "year": "2001"}),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("douban-detail").await;
    let config = ScraperConfig {
        tmdb: None,
        douban: DoubanConfig {
            base_url: server.base_url(),
            enabled: true,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo).expect("scraper builds");
    assert!(scraper.has_douban());

    let tv = scraper
        .douban_detail("12345", Some("电视剧"))
        .await
        .expect("douban tv detail");
    assert_eq!(tv.media_type, MediaType::Tv);
    assert_eq!(tv.title, "某剧");
    let tv_cached = scraper
        .douban_detail("12345", Some("tv"))
        .await
        .expect("douban tv detail cached");
    assert_eq!(tv, tv_cached);
    assert_eq!(server.request_count(), 1);

    let movie = scraper
        .douban_detail("12345", Some("电影"))
        .await
        .expect("douban movie detail");
    assert_eq!(movie.media_type, MediaType::Movie);
    assert_eq!(movie.title, "某电影");
    assert_eq!(server.request_count(), 2);
    assert_eq!(server.paths(), ["/tv/12345", "/movie/12345"]);
}

#[tokio::test]
async fn tmdb_credential_rotation_isolates_l1_l2_and_inflight_cache_keys() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => {
            let key = request.query_param("api_key").unwrap_or_default();
            let (id, title) = if key == "key-a" {
                (1, "Key A Movie")
            } else {
                (2, "Key B Movie")
            };
            MockResponse::json(
                200,
                json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": 1,
                    "results": [{
                        "media_type": "movie",
                        "id": id,
                        "title": title,
                        "original_title": title,
                        "release_date": "2024-01-01"
                    }]
                }),
            )
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("cred-rotation").await;
    let config = |key: &str| ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: server.base_url(),
            api_key: Some(key.to_owned()),
            ..TmdbConfig::default()
        }),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config("key-a"), repo.clone()).expect("scraper builds");
    let first = scraper
        .search("Dune", None, 1, 8)
        .await
        .expect("first search succeeds");
    assert_eq!(first.results[0].title, "Key A Movie");
    assert_eq!(server.request_count(), 1);

    scraper.update_config(config("key-b"));
    let second = scraper
        .search("Dune", None, 1, 8)
        .await
        .expect("search after rotation succeeds");
    assert_eq!(
        second.results[0].title, "Key B Movie",
        "rotated credential must hit upstream and return key-B data"
    );
    assert_eq!(
        server.request_count(),
        2,
        "old key-A L2 entry must not be reused for key-B"
    );
    drop(scraper);

    let restarted = MediaScraper::new(config("key-b"), repo).expect("scraper rebuilds");
    let cached = restarted
        .search("Dune", None, 1, 8)
        .await
        .expect("key-B L2 hit succeeds");
    assert_eq!(cached.results[0].title, "Key B Movie");
    assert_eq!(
        server.request_count(),
        2,
        "key-B L2 entry should be reusable after restart"
    );
}

#[tokio::test]
async fn douban_movie_and_tv_searches_do_not_share_cache() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/movie" => MockResponse::json(
            200,
            json!({
                "subjects": [
                    {"id": "100", "title": "三体", "type": "movie", "year": "2023"},
                    {"id": "200", "title": "三体", "type": "tv", "year": "2023"}
                ]
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("douban-kind").await;
    let scraper = MediaScraper::new(
        ScraperConfig {
            tmdb: None,
            douban: DoubanConfig {
                enabled: true,
                base_url: server.base_url(),
                ..DoubanConfig::default()
            },
            cache_ttl: Duration::from_secs(60),
            l2_max_entries: 64,
            ..ScraperConfig::default()
        },
        repo,
    )
    .expect("scraper builds");
    let movie = scraper
        .search("三体", Some("movie"), 1, 8)
        .await
        .expect("movie search succeeds");
    assert!(!movie.results.is_empty());
    assert!(
        movie
            .results
            .iter()
            .all(|result| result.media_type == MediaType::Movie),
        "movie search must not return tv results"
    );
    let tv = scraper
        .search("三体", Some("tv"), 1, 8)
        .await
        .expect("tv search succeeds");
    assert!(!tv.results.is_empty());
    assert!(
        tv.results
            .iter()
            .all(|result| result.media_type == MediaType::Tv),
        "tv search must not return movie results"
    );
    assert_eq!(
        server.request_count(),
        2,
        "douban movie and tv searches must use independent cache keys"
    );
}
