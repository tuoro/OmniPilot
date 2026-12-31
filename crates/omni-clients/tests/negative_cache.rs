//! MediaScraper 负缓存集成测试（TMDB 缓存路径）。
//!
//! 覆盖：404 负缓存、5xx 短负缓存、clear/invalidate 后立即重查、空搜索结果
//! 负缓存、正缓存不受负缓存影响、SingleFlight 合并与配置热更新清空。

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use omni_clients::{ClientError, DoubanConfig, MediaScraper, ScraperConfig, TmdbConfig};
use serde_json::json;
use sha2::{Digest, Sha256};
use support::{MockResponse, MockServer, test_repo};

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

/// 与 scraper.rs 相同的 FNV-1a 64 位 base_url 指纹（用于构造缓存键）。
fn fnv1a_64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 与 tmdb.rs 相同的凭据指纹（sha256 域分隔前缀的前 8 字节十六进制）。
fn tmdb_credential_fingerprint(api_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"omnipilot:cred:v1:");
    hasher.update(api_key.as_bytes());
    hasher.update(b"\0");
    let digest = hasher.finalize();
    let mut tag = String::with_capacity(16);
    for byte in &digest[..8] {
        tag.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex digit"));
        tag.push(char::from_digit(u32::from(byte & 0x0f), 16).expect("hex digit"));
    }
    tag
}

/// `MediaScraper::search`（sources=all、kind=any）对给定标题产生的缓存键。
fn tmdb_search_key(server: &MockServer, query: &str) -> String {
    format!(
        "v3:tmdb:search_multi:sources=all:lang=zh-CN:cred={}:q={query}:page=1:base={:016x}",
        tmdb_credential_fingerprint(API_KEY),
        fnv1a_64(server.base_url().trim_end_matches('/'))
    )
}

#[tokio::test]
async fn not_found_is_negative_cached_and_skips_upstream() {
    let server = MockServer::start(|_| MockResponse::text(404, "missing")).await;
    let (repo, _dir) = test_repo("negative-not-found").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");

    let first = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(first.is_not_found(), "unexpected error: {first:?}");
    assert!(matches!(first, ClientError::NotFound(_)));
    assert_eq!(server.request_count(), 1);
    assert_eq!(scraper.negative_cache_len(), 1);

    let second = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("negative cache hit is an error");
    assert!(
        matches!(second, ClientError::NotFound(_)),
        "NotFound negative hit must map to ClientError::NotFound: {second:?}"
    );
    assert_eq!(
        server.request_count(),
        1,
        "negative cache hit must not call upstream again"
    );
    assert_eq!(
        repo.count().await.expect("count is queryable"),
        0,
        "negative results must not write positive cache"
    );
}

#[tokio::test]
async fn server_error_is_short_negative_cached_and_skips_upstream() {
    let server = MockServer::start(|_| MockResponse::text(500, "upstream down")).await;
    let (repo, _dir) = test_repo("negative-5xx").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let first = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("500 is an error");
    assert!(
        matches!(first, ClientError::Status { status: 500, .. }),
        "unexpected error: {first:?}"
    );
    assert_eq!(server.request_count(), 1);
    assert_eq!(scraper.negative_cache_len(), 1);

    let second = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("negative cache hit is an error");
    assert!(
        matches!(second, ClientError::Status { status: 503, .. }),
        "transient negative hit must map to Status 503: {second:?}"
    );
    assert_eq!(
        server.request_count(),
        1,
        "5xx negative cache hit must not call upstream again"
    );
}

#[tokio::test]
async fn clear_and_invalidate_negative_cache_trigger_immediate_refetch() {
    let server = MockServer::start(|_| MockResponse::text(404, "missing")).await;
    let (repo, _dir) = test_repo("negative-invalidate").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let key = tmdb_search_key(&server, "Missing Movie");

    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(error.is_not_found());
    assert_eq!(server.request_count(), 1);
    assert_eq!(scraper.negative_cache_len(), 1);

    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("negative cache hit is an error");
    assert!(error.is_not_found());
    assert_eq!(
        server.request_count(),
        1,
        "second call must hit negative cache"
    );

    scraper.invalidate_negative_cache(&key);
    assert_eq!(
        scraper.negative_cache_len(),
        0,
        "invalidate must remove the matching negative key"
    );
    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(error.is_not_found());
    assert_eq!(
        server.request_count(),
        2,
        "invalidated query must hit upstream immediately"
    );
    assert_eq!(scraper.negative_cache_len(), 1);

    scraper.clear_negative_cache();
    assert_eq!(scraper.negative_cache_len(), 0);
    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(error.is_not_found());
    assert_eq!(
        server.request_count(),
        3,
        "cleared query must hit upstream immediately"
    );
}

#[tokio::test]
async fn empty_search_results_are_negative_cached_without_positive_entry() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({"page": 1, "total_pages": 0, "total_results": 0, "results": []}),
        )
    })
    .await;
    let (repo, _dir) = test_repo("negative-empty-search").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");

    let first = scraper
        .search("Nobody", None, 1, 8)
        .await
        .expect("empty search is a successful loader result");
    assert!(first.results.is_empty());
    assert_eq!(server.request_count(), 1);
    assert_eq!(
        scraper.negative_cache_len(),
        1,
        "empty result must write a NotFound negative entry"
    );
    assert_eq!(
        repo.count().await.expect("count is queryable"),
        0,
        "empty result must not write positive cache"
    );

    let second = scraper
        .search("Nobody", None, 1, 8)
        .await
        .expect_err("negative hit returns NotFound");
    assert!(
        matches!(second, ClientError::NotFound(_)),
        "empty result negative hit must map to ClientError::NotFound: {second:?}"
    );
    assert_eq!(
        server.request_count(),
        1,
        "empty-result negative cache must skip upstream"
    );
}

#[tokio::test]
async fn positive_cache_hits_are_not_affected_by_negative_cache() {
    let healthy = Arc::new(AtomicBool::new(false));
    let server = MockServer::start({
        let healthy = Arc::clone(&healthy);
        move |_| {
            if healthy.load(Ordering::SeqCst) {
                MockResponse::json(200, search_payload("Fight Club"))
            } else {
                MockResponse::text(404, "missing")
            }
        }
    })
    .await;
    let (repo, _dir) = test_repo("negative-positive").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");

    let missing = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(missing.is_not_found());
    assert_eq!(server.request_count(), 1);
    assert_eq!(scraper.negative_cache_len(), 1);

    // 清空负缓存后上游恢复：成功结果写正缓存并清除负缓存键。
    scraper.clear_negative_cache();
    healthy.store(true, Ordering::SeqCst);
    let page = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("search succeeds after recovery");
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].title, "Fight Club");
    assert_eq!(server.request_count(), 2);
    assert_eq!(
        scraper.negative_cache_len(),
        0,
        "non-empty success must clear the negative key"
    );

    // 正缓存 L1 命中：不受负缓存逻辑影响，也不再访问上游。
    let cached = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("positive L1 hit");
    assert_eq!(cached, page);
    assert_eq!(
        server.request_count(),
        2,
        "positive L1 hit must skip upstream"
    );
    assert_eq!(scraper.negative_cache_len(), 0);

    // 清空负缓存不影响正缓存。
    scraper.clear_negative_cache();
    let again = scraper
        .search("Fight Club", None, 1, 8)
        .await
        .expect("positive L1 hit after clear");
    assert_eq!(again, page);
    assert_eq!(server.request_count(), 2);

    // L2 正缓存同样不受影响：重建 scraper 后直接命中，不访问上游。
    let restarted = MediaScraper::new(tmdb_only(&server), repo).expect("scraper rebuilds");
    let from_l2 = restarted
        .search("Fight Club", None, 1, 8)
        .await
        .expect("positive L2 hit");
    assert_eq!(from_l2, page);
    assert_eq!(
        server.request_count(),
        2,
        "positive L2 hit must skip upstream"
    );
    assert_eq!(restarted.negative_cache_len(), 0);
}

#[tokio::test]
async fn empty_detail_and_season_payloads_are_negative_cached() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/550" => MockResponse::json(200, json!({"id": 550, "overview": "no title"})),
        "/tv/1396/season/1" => {
            MockResponse::json(200, json!({"id": 1, "name": "Season 1", "episodes": []}))
        }
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("negative-empty-detail").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");

    let info = scraper
        .detail("tmdb", "550", Some("电影"))
        .await
        .expect("detail with empty title still loads");
    assert!(info.title.trim().is_empty());
    assert_eq!(server.request_count(), 1);
    assert_eq!(scraper.negative_cache_len(), 1);

    let second = scraper
        .detail("tmdb", "550", Some("电影"))
        .await
        .expect_err("empty title is negative cached");
    assert!(
        matches!(second, ClientError::NotFound(_)),
        "empty MediaInfo.title negative hit must map to NotFound: {second:?}"
    );
    assert_eq!(server.request_count(), 1);
    assert_eq!(repo.count().await.expect("count is queryable"), 0);

    let episodes = scraper
        .tmdb_season_episodes(1396, 1)
        .await
        .expect("season with empty episodes still loads");
    assert!(episodes.is_empty());
    assert_eq!(server.request_count(), 2);
    assert_eq!(scraper.negative_cache_len(), 2);

    let second = scraper
        .tmdb_season_episodes(1396, 1)
        .await
        .expect_err("empty episodes is negative cached");
    assert!(
        matches!(second, ClientError::NotFound(_)),
        "empty SeasonInfo.episodes negative hit must map to NotFound: {second:?}"
    );
    assert_eq!(server.request_count(), 2);
    assert_eq!(repo.count().await.expect("count is queryable"), 0);
}

#[tokio::test]
async fn config_hot_update_clears_negative_cache() {
    let server = MockServer::start(|_| MockResponse::text(404, "missing")).await;
    let (repo, _dir) = test_repo("negative-hot-update").await;
    let initial = ScraperConfig {
        l2_max_entries: 32,
        ..tmdb_only(&server)
    };
    let scraper = MediaScraper::new(initial.clone(), repo).expect("scraper builds");

    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(error.is_not_found());
    assert_eq!(server.request_count(), 1);
    assert_eq!(scraper.negative_cache_len(), 1);

    // 有效配置未变：L1/generation 保持 no-op，但负缓存仍被清空。
    scraper.update_config(initial.clone());
    assert_eq!(
        scraper.negative_cache_len(),
        0,
        "install_prepared must clear the negative cache even for an unchanged config"
    );
    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(error.is_not_found());
    assert_eq!(server.request_count(), 2, "cleared negative must refetch");
    assert_eq!(scraper.negative_cache_len(), 1);

    // 仅缓存参数变化（缓存键不变）：install_prepared 清空负缓存后重新请求上游。
    scraper.update_config(ScraperConfig {
        l2_max_entries: 16,
        ..initial
    });
    assert_eq!(
        scraper.negative_cache_len(),
        0,
        "install_prepared must clear the negative cache"
    );
    let error = scraper
        .search("Missing Movie", None, 1, 8)
        .await
        .expect_err("404 is an error");
    assert!(error.is_not_found());
    assert_eq!(
        server.request_count(),
        3,
        "after hot update the query must reach upstream again"
    );
}

#[tokio::test]
async fn concurrent_not_found_requests_share_one_upstream_call_and_one_negative_entry() {
    let server =
        MockServer::start(|_| MockResponse::text(404, "missing").delay(Duration::from_millis(80)))
            .await;
    let (repo, _dir) = test_repo("negative-singleflight").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let mut handles = Vec::new();
    for _ in 0..16 {
        let scraper = scraper.clone();
        handles.push(tokio::spawn(async move {
            scraper.search("Missing Movie", None, 1, 8).await
        }));
    }
    for handle in handles {
        let error = handle
            .await
            .expect("task joins")
            .expect_err("404 is an error");
        assert!(error.is_not_found(), "unexpected error: {error:?}");
    }
    assert_eq!(
        server.request_count(),
        1,
        "singleflight must coalesce concurrent 404s"
    );
    assert_eq!(
        scraper.negative_cache_len(),
        1,
        "leader writes exactly one negative entry shared by waiters"
    );
}

#[tokio::test]
async fn in_flight_old_404_does_not_refill_after_clear() {
    let server =
        MockServer::start(|_| MockResponse::text(404, "missing").delay(Duration::from_millis(120)))
            .await;
    let (repo, _dir) = test_repo("negative-in-flight-clear").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo.clone()).expect("scraper builds");
    let in_flight = {
        let scraper = scraper.clone();
        tokio::spawn(async move { scraper.search("Slow Missing", None, 1, 8).await })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    scraper.clear_negative_cache();
    let error = in_flight
        .await
        .expect("task joins")
        .expect_err("404 is an error");
    assert!(error.is_not_found(), "unexpected error: {error:?}");
    assert_eq!(
        scraper.negative_cache_len(),
        0,
        "in-flight old 404 must not refill the cleared negative cache"
    );
    assert_eq!(
        server.request_count(),
        1,
        "only the in-flight request reached upstream so far"
    );

    let second = scraper
        .search("Slow Missing", None, 1, 8)
        .await
        .expect_err("second 404");
    assert!(second.is_not_found());
    assert_eq!(server.request_count(), 2, "cleared key must refetch");
    assert_eq!(scraper.negative_cache_len(), 1);
}
