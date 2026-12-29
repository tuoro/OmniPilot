//! MediaScraper recognize_media / recognize_title / recognize_path 集成测试。

mod support;

use std::time::Duration;

use omni_clients::{DoubanConfig, MediaScraper, ScraperConfig, TmdbConfig};
use omni_core::MediaType;
use omni_meta::MetaInfo;
use serde_json::json;
use support::{MockResponse, MockServer, test_repo};

fn tmdb_only(server: &MockServer) -> ScraperConfig {
    ScraperConfig {
        tmdb: Some(TmdbConfig {
            base_url: server.base_url(),
            api_key: Some("test-key".to_owned()),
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

fn no_provider_config() -> ScraperConfig {
    ScraperConfig {
        tmdb: None,
        douban: DoubanConfig {
            enabled: false,
            ..DoubanConfig::default()
        },
        ..ScraperConfig::default()
    }
}

#[tokio::test]
async fn recognize_title_without_provider_returns_meta_and_no_media() {
    let (repo, _dir) = test_repo("recognize-no-provider").await;
    let scraper = MediaScraper::new(no_provider_config(), repo).expect("scraper builds");
    let context = scraper
        .recognize_title("三体.S01E01.2023.1080p.WEB-DL", "三体")
        .await
        .expect("local recognition never fails");
    assert!(context.media_info.is_none());
    let recognized = scraper
        .recognize_media(&context.meta_info)
        .await
        .expect("recognize_media never fails without providers");
    assert!(recognized.is_none());
}

#[tokio::test]
async fn recognize_path_without_provider_returns_meta_and_no_media() {
    let (repo, _dir) = test_repo("recognize-path-no-provider").await;
    let scraper = MediaScraper::new(no_provider_config(), repo).expect("scraper builds");
    let context = scraper
        .recognize_path("/media/电影/Fight.Club.1999.1080p.BluRay.mkv")
        .await
        .expect("local recognition never fails");
    assert!(context.media_info.is_none());
}

#[tokio::test]
async fn explicit_media_source_and_id_use_detail_endpoint() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/550" => MockResponse::json(
            200,
            json!({
                "id": 550,
                "title": "搏击俱乐部",
                "original_title": "Fight Club",
                "release_date": "1999-10-15"
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("recognize-explicit-id").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let meta = MetaInfo {
        media_type: MediaType::Movie,
        media_source: Some("tmdb".to_owned()),
        media_id: Some("550".to_owned()),
        ..MetaInfo::default()
    };
    let info = scraper
        .recognize_media(&meta)
        .await
        .expect("recognize_media never fails")
        .expect("explicit id resolves");
    assert_eq!(info.tmdb_id, Some(550));
    assert_eq!(info.title, "搏击俱乐部");
    assert_eq!(info.source, "tmdb");
    assert_eq!(server.paths(), ["/movie/550"]);
}

#[tokio::test]
async fn search_by_name_type_and_year_selects_best_match() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/search/tv" => MockResponse::json(
            200,
            json!({
                "page": 1,
                "total_pages": 1,
                "total_results": 2,
                "results": [
                    {"media_type": "tv", "id": 1, "name": "三体", "first_air_date": "2022-01-01"},
                    {"media_type": "tv", "id": 2, "name": "三体", "first_air_date": "2023-01-15"}
                ]
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("recognize-search-year").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let meta = MetaInfo {
        media_type: MediaType::Tv,
        name: "三体".to_owned(),
        year: "2023".to_owned(),
        ..MetaInfo::default()
    };
    let info = scraper
        .recognize_media(&meta)
        .await
        .expect("recognize_media never fails")
        .expect("search finds a match");
    assert_eq!(info.tmdb_id, Some(2), "year must select the 2023 entry");
    assert_eq!(info.media_type, MediaType::Tv);
    assert_eq!(server.paths(), ["/search/tv"]);
}

#[tokio::test]
async fn explicit_detail_failure_falls_back_to_search() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/movie/999" => MockResponse::text(404, "no such movie"),
        "/search/movie" => MockResponse::json(
            200,
            json!({
                "page": 1,
                "total_pages": 1,
                "total_results": 1,
                "results": [
                    {
                        "media_type": "movie",
                        "id": 550,
                        "title": "搏击俱乐部",
                        "original_title": "Fight Club",
                        "release_date": "1999-10-15"
                    }
                ]
            }),
        ),
        _ => MockResponse::text(404, "unexpected path"),
    })
    .await;
    let (repo, _dir) = test_repo("recognize-detail-fallback").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let meta = MetaInfo {
        media_type: MediaType::Movie,
        name: "Fight Club".to_owned(),
        year: "1999".to_owned(),
        media_source: Some("tmdb".to_owned()),
        media_id: Some("999".to_owned()),
        ..MetaInfo::default()
    };
    let info = scraper
        .recognize_media(&meta)
        .await
        .expect("recognize_media never fails")
        .expect("search fallback resolves");
    assert_eq!(info.tmdb_id, Some(550));
    assert_eq!(server.paths(), ["/movie/999", "/search/movie"]);
}

#[tokio::test]
async fn provider_failure_returns_none_not_error() {
    let server = MockServer::start(|_| MockResponse::text(500, "provider down")).await;
    let (repo, _dir) = test_repo("recognize-provider-failure").await;
    let scraper = MediaScraper::new(tmdb_only(&server), repo).expect("scraper builds");

    let meta = MetaInfo {
        media_type: MediaType::Tv,
        name: "三体".to_owned(),
        ..MetaInfo::default()
    };
    let result = scraper
        .recognize_media(&meta)
        .await
        .expect("recognize_media swallows provider failures");
    assert!(result.is_none());
    assert_eq!(server.paths(), ["/search/tv"]);
}
