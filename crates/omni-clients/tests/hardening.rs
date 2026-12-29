//! Round-1 加固回归测试：数据源过滤与缓存隔离、凭据脱敏、缓存字节上限、
//! leader-only 回写、重定向策略、按数据源优先的信号量与豆瓣 ID 校验。

mod support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use omni_clients::{
    ClientError, DoubanClient, DoubanConfig, HttpClient, MAX_RESPONSE_BYTES, MediaScraper,
    MediaSources, ProviderKind, ScraperConfig, TmdbClient, TmdbConfig,
};
use omni_core::MediaType;
use omni_meta::MetaInfo;
use omni_storage::{Database, MetadataCacheRepo};
use serde_json::{Value, json};
use support::{MockResponse, MockServer, TempDir, test_repo};
use url::Url;

fn tmdb_search_payload() -> Value {
    json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "media_type": "movie",
            "id": 550,
            "title": "搏击俱乐部",
            "original_title": "Fight Club",
            "release_date": "1999-10-15"
        }]
    })
}

fn douban_search_payload() -> Value {
    json!({
        "total": 1,
        "subjects": [{"id": "123", "title": "三体", "year": "2023", "rating": {"value": 8.7}}]
    })
}

fn tmdb_movie_detail_payload() -> Value {
    json!({
        "id": 550,
        "title": "搏击俱乐部",
        "original_title": "Fight Club",
        "release_date": "1999-10-15"
    })
}

fn douban_detail_payload() -> Value {
    json!({"id": "123", "title": "豆瓣条目", "year": "2001"})
}

fn tmdb_search_config(server: &MockServer) -> TmdbConfig {
    TmdbConfig {
        base_url: server.base_url(),
        api_key: Some("test-key".to_owned()),
        ..TmdbConfig::default()
    }
}

fn douban_config(server: &MockServer) -> DoubanConfig {
    DoubanConfig {
        base_url: server.base_url(),
        enabled: true,
        ..DoubanConfig::default()
    }
}

fn both_sources(server: &MockServer) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(tmdb_search_config(server)),
        douban: douban_config(server),
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    }
}

/// TMDB 请求带 `api_key`；豆瓣请求带 `q` 且没有 `api_key`。
fn mixed_response(request: &support::MockRequest) -> MockResponse {
    let tmdb = request.has_query_param("api_key");
    match request.path.as_str() {
        "/search/multi" | "/search/movie" | "/search/tv" if tmdb => {
            MockResponse::json(200, tmdb_search_payload())
        }
        "/search/movie" if !tmdb => MockResponse::json(200, douban_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    }
}

/// TMDB 全部 500，豆瓣搜索成功。
fn tmdb_fails_response(request: &support::MockRequest) -> MockResponse {
    if request.has_query_param("api_key") {
        MockResponse::text(500, "tmdb down")
    } else if request.path == "/search/movie" {
        MockResponse::json(200, douban_search_payload())
    } else {
        MockResponse::text(404, "unexpected path")
    }
}

#[test]
fn default_configs_have_all_providers_disabled() {
    assert!(!DoubanConfig::default().enabled);
    let config = ScraperConfig::default();
    assert!(config.tmdb.is_none());
    assert!(!config.douban.enabled);
    assert_eq!(config.l1_max_bytes, 1024 * 1024);
    assert_eq!(config.l1_max_entry_bytes, 512 * 1024);
}

#[tokio::test]
async fn search_with_sources_calls_only_selected_providers() {
    let server = MockServer::start(mixed_response).await;
    let (repo, _dir) = test_repo("sources-filter").await;
    let scraper = MediaScraper::new(both_sources(&server), repo).expect("scraper builds");

    let tmdb = scraper
        .search_with_sources("Fight Club", None, 1, 8, MediaSources::tmdb_only())
        .await
        .expect("tmdb search");
    assert_eq!(tmdb.results.len(), 1);
    assert_eq!(tmdb.results[0].source, "tmdb");
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "tmdb_only must not call douban");
    assert!(requests[0].has_query_param("api_key"));

    let douban = scraper
        .search_with_sources("三体", None, 1, 8, MediaSources::douban_only())
        .await
        .expect("douban search");
    assert_eq!(douban.results.len(), 1);
    assert_eq!(douban.results[0].source, "douban");
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "douban_only must not call tmdb");
    assert!(requests[1].has_query_param("q"));
    assert!(!requests[1].has_query_param("api_key"));
}

#[tokio::test]
async fn tmdb_only_failure_does_not_fall_back_to_douban() {
    let server = MockServer::start(tmdb_fails_response).await;
    let (repo, _dir) = test_repo("sources-no-fallback").await;
    let scraper = MediaScraper::new(both_sources(&server), repo).expect("scraper builds");

    let error = scraper
        .search_with_sources("三体", None, 1, 8, MediaSources::tmdb_only())
        .await
        .expect_err("tmdb failure must surface");
    assert!(
        matches!(error, ClientError::Status { status: 500, .. }),
        "unexpected error: {error:?}"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "tmdb_only failure must not fall back");
    assert!(requests[0].has_query_param("api_key"));

    let page = scraper
        .search_with_sources("三体", None, 1, 8, MediaSources::all())
        .await
        .expect("all falls back to douban");
    assert_eq!(page.results[0].source, "douban");
    assert_eq!(
        server.request_count(),
        3,
        "all: tmdb failure then douban success"
    );
}

#[tokio::test]
async fn douban_only_is_no_provider_when_douban_disabled_even_if_tmdb_configured() {
    let server = MockServer::start(|_| MockResponse::text(500, "should not be called")).await;
    let (repo, _dir) = test_repo("sources-douban-disabled").await;
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo).expect("scraper builds");
    assert!(scraper.has_tmdb());
    assert!(!scraper.has_douban());
    let error = scraper
        .search_with_sources("三体", None, 1, 8, MediaSources::douban_only())
        .await
        .expect_err("douban only is unavailable");
    assert!(
        matches!(error, ClientError::NoProvider),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        server.request_count(),
        0,
        "must not touch tmdb when only douban was selected"
    );
}

#[tokio::test]
async fn all_sources_failure_returns_providers_failed() {
    let server = MockServer::start(|_| MockResponse::text(500, "down")).await;
    let (repo, _dir) = test_repo("sources-both-fail").await;
    let scraper = MediaScraper::new(both_sources(&server), repo).expect("scraper builds");
    let error = scraper
        .search_with_sources("三体", None, 1, 8, MediaSources::all())
        .await
        .expect_err("both providers fail");
    assert!(
        matches!(error, ClientError::ProvidersFailed(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn search_cache_is_isolated_by_source_selection() {
    let server = MockServer::start(mixed_response).await;
    let (repo, _dir) = test_repo("sources-cache-isolation").await;
    let scraper = MediaScraper::new(both_sources(&server), repo).expect("scraper builds");

    // 同样的 title/type 在 tmdb_only 与 douban_only 下都会走同名路径
    // /search/movie，只有缓存键里的 sources 标记能避免串缓存。
    let tmdb = scraper
        .search_with_sources("三体", Some("电影"), 1, 8, MediaSources::tmdb_only())
        .await
        .expect("tmdb only");
    assert_eq!(tmdb.results[0].source, "tmdb");
    assert_eq!(server.request_count(), 1);

    let douban = scraper
        .search_with_sources("三体", Some("电影"), 1, 8, MediaSources::douban_only())
        .await
        .expect("douban only");
    assert_eq!(douban.results[0].source, "douban");
    assert_eq!(
        server.request_count(),
        2,
        "douban_only must not reuse tmdb_only cache entry"
    );

    let all = scraper
        .search_with_sources("三体", Some("电影"), 1, 8, MediaSources::all())
        .await
        .expect("all");
    assert_eq!(all.results[0].source, "tmdb");
    assert_eq!(
        server.request_count(),
        3,
        "all must not reuse tmdb_only cache entry"
    );

    scraper
        .search_with_sources("三体", Some("电影"), 1, 8, MediaSources::all())
        .await
        .expect("all cached");
    scraper
        .search_with_sources("三体", Some("电影"), 1, 8, MediaSources::tmdb_only())
        .await
        .expect("tmdb cached");
    scraper
        .search_with_sources("三体", Some("电影"), 1, 8, MediaSources::douban_only())
        .await
        .expect("douban cached");
    assert_eq!(
        server.request_count(),
        3,
        "each selection is cached independently"
    );
}

#[tokio::test]
async fn recognize_with_sources_requires_a_selected_available_provider() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("recognize-sources-noprovider").await;
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo).expect("scraper builds");
    let meta = MetaInfo {
        name: "Fight Club".to_owned(),
        ..MetaInfo::default()
    };

    let error = scraper
        .recognize_media_with_sources(&meta, MediaSources::douban_only())
        .await
        .expect_err("douban only unavailable");
    assert!(
        matches!(error, ClientError::NoProvider),
        "unexpected error: {error:?}"
    );
    let error = scraper
        .recognize_media_with_sources(
            &meta,
            MediaSources {
                tmdb: false,
                douban: false,
            },
        )
        .await
        .expect_err("empty selection");
    assert!(matches!(error, ClientError::NoProvider));
    assert_eq!(server.request_count(), 0);

    let found = scraper
        .recognize_media_with_sources(&meta, MediaSources::all())
        .await
        .expect("all works with tmdb configured")
        .expect("match found");
    assert_eq!(found.source, "tmdb");
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn recognize_tmdb_only_ignores_explicit_douban_id() {
    let server = MockServer::start(|request| {
        if request.path == "/movie/123" {
            if request.has_query_param("api_key") {
                MockResponse::json(200, tmdb_movie_detail_payload())
            } else {
                MockResponse::json(200, douban_detail_payload())
            }
        } else if request.path == "/search/movie" && request.has_query_param("api_key") {
            MockResponse::json(200, tmdb_search_payload())
        } else {
            MockResponse::text(404, "unexpected path")
        }
    })
    .await;
    let (repo, _dir) = test_repo("recognize-explicit-douban").await;
    let scraper = MediaScraper::new(both_sources(&server), repo).expect("scraper builds");
    let meta = MetaInfo {
        media_type: MediaType::Movie,
        name: "Fight Club".to_owned(),
        media_source: Some("douban".to_owned()),
        media_id: Some("123".to_owned()),
        ..MetaInfo::default()
    };
    let found = scraper
        .recognize_media_with_sources(&meta, MediaSources::tmdb_only())
        .await
        .expect("recognize")
        .expect("tmdb search match");
    assert_eq!(found.source, "tmdb");
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.has_query_param("api_key")),
        "tmdb_only must not request douban detail: {:?}",
        server.paths()
    );

    let found = scraper
        .recognize_media_with_sources(&meta, MediaSources::all())
        .await
        .expect("recognize")
        .expect("douban detail");
    assert_eq!(found.source, "douban");
    assert_eq!(found.title, "豆瓣条目");
    let douban_requests: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| !request.has_query_param("api_key"))
        .collect();
    assert_eq!(douban_requests.len(), 1);
    assert_eq!(douban_requests[0].path, "/movie/123");
}

#[tokio::test]
async fn recognize_cache_keys_include_source_selection() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("recognize-sources-cache").await;
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo).expect("scraper builds");
    let meta = MetaInfo {
        name: "Fight Club".to_owned(),
        ..MetaInfo::default()
    };

    let all = scraper
        .recognize_media_with_sources(&meta, MediaSources::all())
        .await
        .expect("all")
        .expect("found");
    assert_eq!(all.source, "tmdb");
    assert_eq!(server.request_count(), 1);

    let tmdb = scraper
        .recognize_media_with_sources(&meta, MediaSources::tmdb_only())
        .await
        .expect("tmdb only")
        .expect("found");
    assert_eq!(tmdb.source, "tmdb");
    assert_eq!(
        server.request_count(),
        2,
        "tmdb_only must not reuse the all() cache entry"
    );

    scraper
        .recognize_media_with_sources(&meta, MediaSources::tmdb_only())
        .await
        .expect("cached")
        .expect("found");
    assert_eq!(server.request_count(), 2, "tmdb_only repeat must be cached");
}

#[tokio::test]
async fn recognize_with_sources_returns_none_on_provider_failure() {
    let server = MockServer::start(|_| MockResponse::text(500, "down")).await;
    let (repo, _dir) = test_repo("recognize-sources-failure").await;
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo).expect("scraper builds");
    let meta = MetaInfo {
        name: "Fight Club".to_owned(),
        ..MetaInfo::default()
    };
    let result = scraper
        .recognize_media_with_sources(&meta, MediaSources::tmdb_only())
        .await
        .expect("provider failure is best effort");
    assert!(result.is_none());
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn clients_reject_unsafe_base_urls_without_echoing_them() {
    for raw in [
        "https://user:pw@example.com/3",
        "https://example.com/3?api_key=SECRET_QUERY_KEY",
        "https://example.com/3#frag",
        "ftp://example.com/3",
        "   ",
    ] {
        let error = TmdbClient::new(TmdbConfig {
            base_url: raw.to_owned(),
            api_key: Some("key".to_owned()),
            ..TmdbConfig::default()
        })
        .err()
        .expect("tmdb rejects unsafe base_url");
        assert!(matches!(error, ClientError::Config(_)), "{raw}: {error:?}");
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("SECRET_QUERY_KEY"));
        assert!(!rendered.contains("example.com"));
        assert!(!rendered.contains("pw@"));

        let error = DoubanClient::new(DoubanConfig {
            base_url: raw.to_owned(),
            enabled: true,
            ..DoubanConfig::default()
        })
        .err()
        .expect("douban rejects unsafe base_url");
        assert!(matches!(error, ClientError::Config(_)), "{raw}: {error:?}");
        assert!(!format!("{error} {error:?}").contains("example.com"));
    }
    let (repo, _dir) = test_repo("invalid-base-url").await;
    let error = MediaScraper::new(
        ScraperConfig {
            tmdb: Some(TmdbConfig {
                base_url: "https://example.com/3?x=1".to_owned(),
                api_key: Some("key".to_owned()),
                ..TmdbConfig::default()
            }),
            ..ScraperConfig::default()
        },
        repo,
    )
    .err()
    .expect("scraper rejects invalid tmdb base_url");
    assert!(matches!(error, ClientError::Config(_)));
}

#[tokio::test]
async fn transport_error_does_not_leak_api_key() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind free port");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let client = TmdbClient::new(TmdbConfig {
        base_url: format!("http://{addr}"),
        api_key: Some("SECRET_TMDB_KEY".to_owned()),
        ..TmdbConfig::default()
    })
    .expect("client builds");
    let error = client
        .search_multi("Fight Club", 1)
        .await
        .expect_err("connection refused");
    let rendered = format!("{error} {error:?}");
    assert!(
        !rendered.contains("SECRET_TMDB_KEY"),
        "secret leaked: {rendered}"
    );
    assert!(!rendered.contains("api_key="), "url leaked: {rendered}");
}

#[tokio::test]
async fn provider_error_message_redacts_echoed_api_key() {
    let server =
        MockServer::start(|request| MockResponse::text(500, &format!("echo {}", request.target)))
            .await;
    let client = TmdbClient::new(TmdbConfig {
        base_url: server.base_url(),
        api_key: Some("SECRET_TMDB_KEY".to_owned()),
        ..TmdbConfig::default()
    })
    .expect("client builds");
    let error = client
        .search_multi("Fight Club", 1)
        .await
        .expect_err("500 is an error");
    let rendered = format!("{error} {error:?}");
    assert!(
        !rendered.contains("SECRET_TMDB_KEY"),
        "secret leaked: {rendered}"
    );
    assert!(
        rendered.contains("[REDACTED]"),
        "redaction marker missing: {rendered}"
    );
}

#[tokio::test]
async fn configured_secrets_are_redacted_even_without_parameter_name() {
    let body = "bad key SECRET/KEY+VAL encoded SECRET%2FKEY%2BVAL bearer SECRET_BEARER/TOKEN+1 bearer_encoded SECRET_BEARER%2FTOKEN%2B1";
    let server = MockServer::start(move |_request| MockResponse::text(500, body)).await;
    let client = TmdbClient::new(TmdbConfig {
        base_url: server.base_url(),
        api_key: Some("SECRET/KEY+VAL".to_owned()),
        bearer_token: Some("SECRET_BEARER/TOKEN+1".to_owned()),
        ..TmdbConfig::default()
    })
    .expect("client builds");
    let error = client
        .search_multi("Fight Club", 1)
        .await
        .expect_err("500 is an error");
    let rendered = format!("{error} {error:?}");
    for secret in [
        "SECRET/KEY+VAL",
        "SECRET%2FKEY%2BVAL",
        "SECRET_BEARER/TOKEN+1",
        "SECRET_BEARER%2FTOKEN%2B1",
    ] {
        assert!(!rendered.contains(secret), "secret leaked: {rendered}");
    }
    assert!(
        rendered.contains("[REDACTED]"),
        "redaction marker missing: {rendered}"
    );
}

#[tokio::test]
async fn oversized_payload_is_not_cached_in_l1_or_l2() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("oversized-entry").await;
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l1_max_entry_bytes: 32,
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config, repo.clone()).expect("scraper builds");
    let first = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search still returns oversized payload");
    assert_eq!(first.results.len(), 1);
    assert_eq!(
        repo.count().await.expect("count"),
        0,
        "oversized payload must not be written to L2"
    );
    scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search again");
    assert_eq!(
        server.request_count(),
        2,
        "oversized payload must not be cached in L1 either"
    );
}

#[tokio::test]
async fn oversized_http_response_is_not_cached() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::new(200).body(vec![b'x'; MAX_RESPONSE_BYTES + 1]),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("oversized-response").await;
    let scraper = MediaScraper::new(
        ScraperConfig {
            tmdb: Some(tmdb_search_config(&server)),
            douban: DoubanConfig {
                enabled: false,
                ..DoubanConfig::default()
            },
            cache_ttl: Duration::from_secs(60),
            ..ScraperConfig::default()
        },
        repo.clone(),
    )
    .expect("scraper builds");
    let error = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("oversized response is rejected");
    assert!(
        matches!(error, ClientError::ResponseTooLarge { .. }),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        repo.count().await.expect("count"),
        0,
        "oversized response must not be cached in L2"
    );
    let error = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("still rejected");
    assert!(matches!(error, ClientError::ResponseTooLarge { .. }));
    assert_eq!(
        server.request_count(),
        2,
        "oversized response must not be cached in L1"
    );
}

#[tokio::test]
async fn concurrent_searches_write_cache_once_from_leader_only() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => {
            MockResponse::json(200, tmdb_search_payload()).delay(Duration::from_millis(80))
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let dir = TempDir::new("leader-only-writes");
    let database = Database::init(
        &format!("sqlite://{}", dir.path().join("cache.db").display()),
        4,
    )
    .await
    .expect("database initializes");
    let pool = database.pool().clone();
    let repo = MetadataCacheRepo::new(pool.clone());
    for statement in [
        "CREATE TABLE cache_write_log (n INTEGER NOT NULL)",
        "INSERT INTO cache_write_log (n) VALUES (0)",
        "CREATE TRIGGER metadata_cache_insert AFTER INSERT ON metadata_cache BEGIN UPDATE cache_write_log SET n = n + 1; END",
        "CREATE TRIGGER metadata_cache_update AFTER UPDATE ON metadata_cache BEGIN UPDATE cache_write_log SET n = n + 1; END",
    ] {
        sqlx::query(statement)
            .execute(&pool)
            .await
            .expect("cache write log schema");
    }
    let scraper = MediaScraper::new(
        ScraperConfig {
            tmdb: Some(tmdb_search_config(&server)),
            douban: DoubanConfig {
                enabled: false,
                ..DoubanConfig::default()
            },
            cache_ttl: Duration::from_secs(60),
            l2_max_entries: 64,
            ..ScraperConfig::default()
        },
        repo.clone(),
    )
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
        assert_eq!(page.results.len(), 1);
    }
    assert_eq!(
        server.request_count(),
        1,
        "singleflight must coalesce 32 callers"
    );
    let writes: i64 = sqlx::query_scalar("SELECT n FROM cache_write_log")
        .fetch_one(&pool)
        .await
        .expect("log readable");
    assert_eq!(
        writes, 1,
        "only the leader may write the cache (waiters must not)"
    );
    assert_eq!(repo.count().await.expect("count"), 1);

    scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("cached search");
    assert_eq!(server.request_count(), 1);
    let writes_after: i64 = sqlx::query_scalar("SELECT n FROM cache_write_log")
        .fetch_one(&pool)
        .await
        .expect("log readable");
    assert_eq!(writes_after, 1, "cache hits must not write");
}

#[tokio::test]
async fn l2_hit_inherits_remaining_ttl_into_l1() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let dir = TempDir::new("l2-remaining-ttl");
    let database = Database::init(
        &format!("sqlite://{}", dir.path().join("cache.db").display()),
        2,
    )
    .await
    .expect("database initializes");
    let pool = database.pool().clone();
    let repo = MetadataCacheRepo::new(pool.clone());
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    };
    let writer = MediaScraper::new(config.clone(), repo.clone()).expect("scraper builds");
    writer
        .search("Fight Club", None, 1, 8)
        .await
        .expect("initial search populates L2");
    assert_eq!(server.request_count(), 1);
    let key: String = sqlx::query_scalar("SELECT cache_key FROM metadata_cache")
        .fetch_one(&pool)
        .await
        .expect("cache key readable");

    // 将 L2 剩余 TTL 缩短为约 2 秒；随后用全新实例（空 L1）触发 L2 回填。
    let now_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_secs();
    let expires_at = i64::try_from(now_seconds).expect("timestamp fits") + 2;
    sqlx::query("UPDATE metadata_cache SET expires_at = ?1 WHERE cache_key = ?2")
        .bind(expires_at)
        .bind(&key)
        .execute(&pool)
        .await
        .expect("expires_at updated");

    let reader = MediaScraper::new(config, repo.clone()).expect("scraper builds");
    let page = reader
        .search("Fight Club", None, 1, 8)
        .await
        .expect("L2 hit returns cached payload");
    assert_eq!(page.results.len(), 1);
    assert_eq!(
        server.request_count(),
        1,
        "fresh L2 hit must not call the network"
    );

    tokio::time::sleep(Duration::from_secs(3)).await;
    let page = reader
        .search("Fight Club", None, 1, 8)
        .await
        .expect("expired entry is refetched");
    assert_eq!(page.results.len(), 1);
    assert_eq!(
        server.request_count(),
        2,
        "L1 backfill must inherit the remaining L2 TTL instead of extending it"
    );
}

#[tokio::test]
async fn oversized_l2_payload_is_returned_but_not_backfilled_into_l1() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let dir = TempDir::new("l2-oversized-backfill");
    let database = Database::init(
        &format!("sqlite://{}", dir.path().join("cache.db").display()),
        2,
    )
    .await
    .expect("database initializes");
    let pool = database.pool().clone();
    let repo = MetadataCacheRepo::new(pool.clone());
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    };
    let writer = MediaScraper::new(config.clone(), repo.clone()).expect("scraper builds");
    writer
        .search("Fight Club", None, 1, 8)
        .await
        .expect("initial search populates L2");
    let key: String = sqlx::query_scalar("SELECT cache_key FROM metadata_cache")
        .fetch_one(&pool)
        .await
        .expect("cache key readable");

    // 新实例的空 L1 + 极小单条上限：L2 命中仍应返回，但不得回填 L1。
    let reader = MediaScraper::new(
        ScraperConfig {
            l1_max_entry_bytes: 32,
            ..config
        },
        repo.clone(),
    )
    .expect("scraper builds");
    let page = reader
        .search("Fight Club", None, 1, 8)
        .await
        .expect("oversized L2 entry still returns");
    assert_eq!(page.results.len(), 1);
    assert_eq!(server.request_count(), 1);

    sqlx::query("DELETE FROM metadata_cache WHERE cache_key = ?1")
        .bind(&key)
        .execute(&pool)
        .await
        .expect("L2 row deleted");
    reader
        .search("Fight Club", None, 1, 8)
        .await
        .expect("refetch after L2 removal");
    assert_eq!(
        server.request_count(),
        2,
        "oversized L2 hit must not be backfilled into L1"
    );
}

#[tokio::test]
async fn stale_generation_leader_skips_l2_write() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => {
            MockResponse::json(200, tmdb_search_payload()).delay(Duration::from_millis(150))
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("stale-generation").await;
    let config = ScraperConfig {
        tmdb: Some(tmdb_search_config(&server)),
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        cache_ttl: Duration::from_secs(60),
        l2_max_entries: 64,
        ..ScraperConfig::default()
    };
    let scraper = MediaScraper::new(config.clone(), repo.clone()).expect("scraper builds");
    let search_scraper = scraper.clone();
    let handle = tokio::spawn(async move { search_scraper.search("Fight Club", None, 1, 8).await });
    for _ in 0..100 {
        if server.request_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.request_count(), 1, "loader is in flight");
    scraper.update_config(ScraperConfig {
        global_concurrency: 4,
        ..config
    });
    let page = handle.await.expect("task joins").expect("search completes");
    assert_eq!(page.results.len(), 1);
    assert_eq!(
        repo.count().await.expect("count"),
        0,
        "stale leader must skip the L2 write"
    );
    scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("second search refetches");
    assert_eq!(
        server.request_count(),
        2,
        "stale generation must not write L2 or L1"
    );
}

#[tokio::test]
async fn same_origin_redirect_is_followed() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/multi" => MockResponse::new(302).header("Location", "/final"),
        "/final" => MockResponse::json(200, tmdb_search_payload()),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let client = TmdbClient::new(tmdb_search_config(&server)).expect("client builds");
    let page = client
        .search_multi("Fight Club", 1)
        .await
        .expect("same-origin redirect is allowed");
    assert_eq!(page.results.len(), 1);
    assert_eq!(server.paths(), ["/search/multi", "/final"]);
}

#[tokio::test]
async fn cross_host_redirect_is_rejected() {
    let target = MockServer::start(|_| MockResponse::json(200, tmdb_search_payload())).await;
    let redirect_to = target.base_url().replace("127.0.0.1", "localhost");
    let source = MockServer::start(move |_| {
        MockResponse::new(302).header("Location", &format!("{redirect_to}/search/multi"))
    })
    .await;
    let client = TmdbClient::new(tmdb_search_config(&source)).expect("client builds");
    let error = client
        .search_multi("Fight Club", 1)
        .await
        .expect_err("cross-host redirect is rejected");
    let rendered = format!("{error} {error:?}");
    assert!(
        rendered.to_lowercase().contains("redirect"),
        "unexpected error: {rendered}"
    );
    assert_eq!(
        target.request_count(),
        0,
        "cross-host target must never be requested"
    );
}

#[tokio::test]
async fn douban_rejects_path_injection_ids_without_network() {
    let server = MockServer::start(|_| MockResponse::text(500, "should not be called")).await;
    let client = DoubanClient::new(douban_config(&server)).expect("client builds");
    for id in ["../123", "123?x", "12a", "", "   ", "123/extra", "123#frag"] {
        let error = client.movie_detail(id).await.expect_err("invalid movie id");
        assert!(
            matches!(error, ClientError::Config(_)),
            "movie_detail({id:?}): {error:?}"
        );
        let error = client.tv_detail(id).await.expect_err("invalid tv id");
        assert!(
            matches!(error, ClientError::Config(_)),
            "tv_detail({id:?}): {error:?}"
        );
        let error = client
            .detail(id, None)
            .await
            .expect_err("invalid detail id");
        assert!(
            matches!(error, ClientError::Config(_)),
            "detail({id:?}): {error:?}"
        );
    }
    assert_eq!(server.request_count(), 0);

    let (repo, _dir) = test_repo("douban-id-validation").await;
    let scraper = MediaScraper::new(
        ScraperConfig {
            tmdb: None,
            douban: douban_config(&server),
            ..ScraperConfig::default()
        },
        repo,
    )
    .expect("scraper builds");
    let error = scraper
        .douban_detail("../x", None)
        .await
        .expect_err("invalid id through scraper");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn tmdb_saturation_does_not_block_douban() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tmdb" => MockResponse::text(200, "ok").delay(Duration::from_millis(400)),
        "/douban" => MockResponse::text(200, "ok"),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let http = HttpClient::new(2, 1).expect("http client builds");
    let tmdb_url = Url::parse(&format!("{}/tmdb", server.base_url())).expect("url parses");
    let douban_url = Url::parse(&format!("{}/douban", server.base_url())).expect("url parses");

    let first = tokio::spawn({
        let http = http.clone();
        let url = tmdb_url.clone();
        async move {
            http.get_bytes(ProviderKind::Tmdb, &url, &[], Duration::from_secs(5), &[])
                .await
        }
    });
    for _ in 0..500 {
        if server.request_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(server.request_count(), 1, "first tmdb request is in flight");
    let second = tokio::spawn({
        let http = http.clone();
        let url = tmdb_url.clone();
        async move {
            http.get_bytes(ProviderKind::Tmdb, &url, &[], Duration::from_secs(5), &[])
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let douban = tokio::time::timeout(
        Duration::from_millis(200),
        http.get_bytes(
            ProviderKind::Douban,
            &douban_url,
            &[],
            Duration::from_secs(5),
            &[],
        ),
    )
    .await;
    assert!(
        douban.is_ok(),
        "saturated tmdb must not block douban (per-source permit acquired first)"
    );
    assert!(douban.expect("timeout did not fire").is_ok());

    first
        .await
        .expect("task joins")
        .expect("first tmdb request succeeds");
    second
        .await
        .expect("task joins")
        .expect("second tmdb request succeeds");
}
