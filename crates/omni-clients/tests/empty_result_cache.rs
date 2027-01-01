//! 空结果 L1 缓存与手动失效（TMDB 缓存路径）集成测试。

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use omni_clients::{
    ClientError, DoubanConfig, MediaScraper, MediaSources, ScraperConfig, TmdbConfig,
};
use omni_core::MediaType;
use omni_storage::{Database, MetadataCacheRepo};
use serde_json::json;
use support::{MockResponse, MockServer, TempDir, test_repo};

const API_KEY: &str = "test-key";

fn tmdb_only(server: &MockServer) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: server.base_url(),
            api_key: Some(API_KEY.to_owned()),
            ..TmdbConfig::default()
        }),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    }
}

fn search_payload(title: &str) -> serde_json::Value {
    json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "media_type": "movie",
            "id": 550,
            "title": title,
            "original_title": title,
            "release_date": "1999-10-15"
        }]
    })
}

fn empty_search() -> serde_json::Value {
    json!({"page": 1, "total_pages": 0, "total_results": 0, "results": []})
}

#[tokio::test]
async fn empty_search_is_cached_in_l1_only_and_repeats_identically() {
    let server = MockServer::start(|_| MockResponse::json(200, empty_search())).await;
    let (repo, _dir) = test_repo("empty-l1-search").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");

    let first = scraper
        .search("Nobody", None, 1, 8)
        .await
        .expect("empty search succeeds");
    assert!(first.results.is_empty());
    assert_eq!(server.request_count(), 1);
    assert_eq!(repo.count().await.expect("count"), 0);

    let second = scraper
        .search("Nobody", None, 1, 8)
        .await
        .expect("empty search is a normal L1 hit");
    assert_eq!(second, first);
    assert_eq!(server.request_count(), 1);

    let restarted = MediaScraper::new(tmdb_only(&server), repo).expect("scraper rebuilds");
    let from_l2 = restarted
        .search("Nobody", None, 1, 8)
        .await
        .expect("empty result is fetched again without L2");
    assert_eq!(from_l2, first);
    assert_eq!(
        server.request_count(),
        2,
        "empty result must not be persisted to L2"
    );
}

#[tokio::test]
async fn empty_detail_and_season_are_cached_in_l1() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/550" => MockResponse::json(200, json!({"id": 550, "overview": "no title"})),
        "/tv/1396/season/1" => {
            MockResponse::json(200, json!({"id": 1, "name": "Season 1", "episodes": []}))
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("empty-l1-detail").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");

    let info = scraper
        .detail("tmdb", "550", Some("电影"))
        .await
        .expect("detail with empty title succeeds");
    assert!(info.title.trim().is_empty());
    let info_again = scraper
        .detail("tmdb", "550", Some("电影"))
        .await
        .expect("empty detail is a normal L1 hit");
    assert_eq!(info_again, info);
    assert_eq!(server.request_count(), 1);

    let episodes = scraper
        .tmdb_season_episodes(1396, 1)
        .await
        .expect("season with empty episodes succeeds");
    assert!(episodes.is_empty());
    let episodes_again = scraper
        .tmdb_season_episodes(1396, 1)
        .await
        .expect("empty season is a normal L1 hit");
    assert_eq!(episodes_again, episodes);
    assert_eq!(server.request_count(), 2);
    assert_eq!(repo.count().await.expect("count"), 0);
}

#[tokio::test]
async fn transient_and_not_found_errors_are_not_cached() {
    let healthy = Arc::new(AtomicBool::new(false));
    let requests = Arc::new(AtomicUsize::new(0));
    let server = MockServer::start({
        let healthy = Arc::clone(&healthy);
        let requests = Arc::clone(&requests);
        move |_| {
            requests.fetch_add(1, Ordering::SeqCst);
            if healthy.load(Ordering::SeqCst) {
                MockResponse::json(200, search_payload("Fight Club"))
            } else {
                MockResponse::text(500, "upstream down")
            }
        }
    })
    .await;
    let (repo, _dir) = test_repo("empty-no-transient-cache").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let first = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("500 is an error");
    assert!(matches!(first, ClientError::Status { status: 500, .. }));
    let second = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("500 is retried");
    assert!(matches!(second, ClientError::Status { status: 500, .. }));
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    healthy.store(true, Ordering::SeqCst);
    let page = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("recovered upstream succeeds");
    assert_eq!(page.results[0].title, "Fight Club");
    assert_eq!(requests.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn not_found_and_timeout_are_not_cached() {
    let not_found = MockServer::start(|_| MockResponse::text(404, "missing")).await;
    let (repo, _dir) = test_repo("empty-no-404-cache").await;
    let scraper = MediaScraper::new(tmdb_only(&not_found), repo).expect("scraper builds");
    for _ in 0..2 {
        let error = scraper
            .search("Missing Movie", None, 1, 8)
            .await
            .expect_err("404 is an error");
        assert!(error.is_not_found());
    }
    assert_eq!(not_found.request_count(), 2);

    let slow = MockServer::start(|_| {
        MockResponse::json(200, search_payload("Fight Club")).delay(Duration::from_millis(200))
    })
    .await;
    let (repo, _dir) = test_repo("empty-no-timeout-cache").await;
    let mut config = tmdb_only(&slow);
    if let Some(tmdb) = config.tmdb.as_mut() {
        tmdb.timeout = Duration::from_millis(30);
    }
    let scraper = MediaScraper::new(config, repo).expect("scraper builds");
    for _ in 0..2 {
        let error = scraper
            .search("Fight Club", None, 1, 8)
            .await
            .expect_err("timeout is an error");
        assert!(
            matches!(error, ClientError::Timeout(_)),
            "unexpected: {error:?}"
        );
    }
    assert_eq!(slow.request_count(), 2);
}

#[tokio::test]
async fn invalidate_all_clears_l1_empty_result_and_refetches() {
    let healthy = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let healthy = Arc::clone(&healthy);
        move |_| {
            if healthy.load(Ordering::SeqCst) {
                MockResponse::json(200, search_payload("Fight Club"))
            } else {
                MockResponse::json(200, empty_search())
            }
        }
    })
    .await;
    let (repo, _dir) = test_repo("empty-invalidate-all").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let empty = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("empty search succeeds");
    assert!(empty.results.is_empty());
    assert_eq!(server.request_count(), 1);

    healthy.store(true, Ordering::SeqCst);
    scraper.invalidate_all();
    let page = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("manual reidentify queries upstream immediately");
    assert_eq!(page.results[0].title, "Fight Club");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn legacy_empty_l2_entry_is_treated_as_miss() {
    let server = MockServer::start(|_| MockResponse::json(200, search_payload("Fight Club"))).await;
    let dir = TempDir::new("legacy-empty-l2");
    let database = Database::init(
        &format!("sqlite://{}", dir.path().join("cache.db").display()),
        2,
    )
    .await
    .expect("database initializes");
    let pool = database.pool().clone();
    let repo = MetadataCacheRepo::new(pool.clone());
    let config = tmdb_only(&server);
    let scraper = MediaScraper::new(config.clone(), repo.clone()).expect("scraper builds");
    let first = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("first search succeeds");
    assert_eq!(first.results[0].title, "Fight Club");
    assert_eq!(server.request_count(), 1);
    let key: String = sqlx::query_scalar("SELECT cache_key FROM metadata_cache")
        .fetch_one(&pool)
        .await
        .expect("cache key");
    sqlx::query("UPDATE metadata_cache SET payload = ?1 WHERE cache_key = ?2")
        .bind(empty_search().to_string())
        .bind(&key)
        .execute(&pool)
        .await
        .expect("overwrite with legacy empty payload");

    let restarted = MediaScraper::new(config, repo).expect("scraper rebuilds");
    let second = restarted
        .search("Fight Club", None, 1, 8)
        .await
        .expect("second search succeeds");
    assert_eq!(
        server.request_count(),
        2,
        "legacy empty L2 entry must be treated as a miss"
    );
    assert_eq!(second.results[0].title, "Fight Club");
}

fn douban_only(server: &MockServer) -> ScraperConfig {
    ScraperConfig {
        tmdb: None,
        douban: DoubanConfig {
            base_url: server.base_url(),
            enabled: true,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    }
}

#[tokio::test]
async fn douban_filtered_empty_result_is_cached_in_l1_only_and_refetches_after_invalidate() {
    let tv_only = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let tv_only = Arc::clone(&tv_only);
        move |_| {
            if tv_only.load(Ordering::SeqCst) {
                MockResponse::json(
                    200,
                    json!({
                        "subjects": [{"id": 1, "title": "三体", "type": "tv", "year": "2023"}]
                    }),
                )
            } else {
                MockResponse::json(
                    200,
                    json!({
                        "subjects": [{"id": 2, "title": "三体", "type": "movie", "year": "2023"}]
                    }),
                )
            }
        }
    })
    .await;
    let (repo, _dir) = test_repo("douban-filtered-empty").await;
    let scraper = MediaScraper::new(douban_only(&server), repo.clone()).expect("scraper builds");

    let first = scraper
        .search_with_sources("三体", Some("tv"), 1, 8, MediaSources::douban_only())
        .await
        .expect("filtered empty search succeeds");
    assert!(first.results.is_empty());
    assert_eq!(server.request_count(), 1);
    assert_eq!(
        repo.count().await.expect("count"),
        0,
        "filtered empty result must not be persisted to L2"
    );

    let second = scraper
        .search_with_sources("三体", Some("tv"), 1, 8, MediaSources::douban_only())
        .await
        .expect("filtered empty result is an L1 hit");
    assert!(second.results.is_empty());
    assert_eq!(server.request_count(), 1);

    tv_only.store(true, Ordering::SeqCst);
    scraper.invalidate_all();
    let refetched = scraper
        .search_with_sources("三体", Some("tv"), 1, 8, MediaSources::douban_only())
        .await
        .expect("invalidate forces a refetch");
    assert_eq!(refetched.results.len(), 1);
    assert_eq!(refetched.results[0].media_type, MediaType::Tv);
    assert_eq!(server.request_count(), 2);
}
