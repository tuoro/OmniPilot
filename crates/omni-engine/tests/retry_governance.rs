//! 订阅巡检失败重试与手动暂停治理引擎测试。

mod common;

use std::net::SocketAddr;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use common::{Harness, spawn_router};
use omni_clients::ScraperConfig;
use omni_core::MediaType;
use omni_storage::{
    DownloaderKind, NewDownloader, NewPriorityProfile, NewSite, NewSubscription, SubscriptionStatus,
};

fn new_subscription(
    admin_id: i64,
    downloader_id: i64,
    profile_id: Option<i64>,
    interval: i64,
) -> NewSubscription {
    NewSubscription {
        user_id: admin_id,
        title: "Show".to_owned(),
        media_type: MediaType::Tv,
        media_source: "tmdb".to_owned(),
        media_id: "999".to_owned(),
        year: Some(2024),
        season: Some(2),
        episode_offset: 0,
        total_episodes: Some(1),
        downloaded_episodes: Vec::new(),
        quality_filter: None,
        resolution_filter: None,
        site_ids: Vec::new(),
        downloader_id: Some(downloader_id),
        save_path: None,
        status: SubscriptionStatus::Active,
        check_interval_secs: interval,
        next_check_at: Some(1),
        priority_profile_id: profile_id,
    }
}

async fn add_downloader(harness: &Harness, name: &str) -> i64 {
    harness
        .downloaders
        .create(&NewDownloader {
            name: name.to_owned(),
            kind: DownloaderKind::Qbittorrent,
            base_url: "http://127.0.0.1:9".to_owned(),
            username: Some("admin".to_owned()),
            password: Some("{{SECRET_8n4pe5mg}}".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: true,
            is_active: true,
            timeout_secs: 1,
        })
        .await
        .expect("downloader creates")
        .id
}

async fn spawn_rss_site(status: StatusCode, body: String) -> SocketAddr {
    let router = Router::new().route(
        "/feed.xml",
        get(move || {
            let body = body.clone();
            async move {
                (
                    status,
                    [(header::CONTENT_TYPE, "application/rss+xml; charset=utf-8")],
                    body,
                )
                    .into_response()
            }
        }),
    );
    spawn_router(router).await
}

async fn add_rss_site(harness: &Harness, name: &str, addr: SocketAddr) -> i64 {
    let url = format!("http://{addr}");
    harness
        .sites
        .create(&NewSite {
            name: name.to_owned(),
            domain: format!("{}.test", name.to_lowercase()),
            url: url.clone(),
            priority: 1,
            rss: Some(format!("{url}/feed.xml")),
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note: None,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 5,
            is_active: true,
        })
        .await
        .expect("site creates")
        .id
}

#[tokio::test]
async fn subscription_failures_retry_at_bounded_interval_without_pausing() {
    let harness = Harness::new("prc-retry-gov", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = add_downloader(&harness, "qb-retry").await;
    let profile = harness
        .priority_profiles
        .create(&NewPriorityProfile {
            name: "Corrupted".to_owned(),
            description: String::new(),
            is_default: false,
            rules_json: r#"{"filter":{"resolutions":["720p"]},"weights":{},"custom_rules":[]}"#
                .to_owned(),
        })
        .await
        .expect("profile creates");
    let record = harness
        .subscription_service
        .create(
            &admin,
            new_subscription(admin.id, downloader_id, Some(profile.id), 3_600),
        )
        .await
        .expect("subscription creates");
    sqlx::query("UPDATE priority_profiles SET rules_json = ? WHERE id = ?")
        .bind("not valid json")
        .bind(profile.id)
        .execute(harness.db.pool())
        .await
        .expect("corrupt rules");

    for _ in 0..12 {
        let before = omni_storage::unix_now();
        harness
            .subscription_service
            .check_due(record.id)
            .await
            .expect("scheduled check completes with failure outcome");
        let current = harness
            .subscriptions
            .get_by_id(record.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(current.status, SubscriptionStatus::Active);
        assert!(
            current
                .last_error
                .as_deref()
                .is_some_and(|error| !error.is_empty()),
            "failure error recorded"
        );
        let delta = current.next_check_at - before;
        assert!(
            (1_800..=1_805).contains(&delta),
            "failure retry must be capped at 30 minutes, got {delta}s"
        );
    }

    let manual = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("active subscription manual check still works");
    assert_eq!(manual.subscription.status, SubscriptionStatus::Active);
    assert!(manual.subscription.last_error.is_some());

    sqlx::query("UPDATE priority_profiles SET rules_json = ? WHERE id = ?")
        .bind(r#"{"filter":{"resolutions":["720p"]},"weights":{},"custom_rules":[]}"#)
        .bind(profile.id)
        .execute(harness.db.pool())
        .await
        .expect("restore rules");
    let before = omni_storage::unix_now();
    let recovered = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("successful manual check");
    assert_eq!(recovered.subscription.last_error, None);
    assert_eq!(recovered.subscription.status, SubscriptionStatus::Active);
    let delta = recovered.subscription.next_check_at - before;
    assert!(
        (3_600..=3_605).contains(&delta),
        "success must use the configured interval, got {delta}s"
    );
}

#[tokio::test]
async fn manual_pause_is_preserved_and_failures_never_auto_pause() {
    let harness = Harness::new("prc-manual-pause", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = add_downloader(&harness, "qb-manual-pause").await;
    let record = harness
        .subscription_service
        .create(&admin, new_subscription(admin.id, downloader_id, None, 300))
        .await
        .expect("subscription creates");

    harness
        .subscription_service
        .pause(&admin, record.id)
        .await
        .expect("manual pause");
    let paused = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(paused.status, SubscriptionStatus::Paused);
    harness
        .subscription_service
        .check_due(record.id)
        .await
        .expect("paused scheduled check is no-op");
    let still = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(still.status, SubscriptionStatus::Paused);
    let conflict = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect_err("paused manual check conflicts");
    assert!(matches!(conflict, omni_engine::SubscribeError::Conflict(_)));

    harness
        .subscription_service
        .resume(&admin, record.id)
        .await
        .expect("resume");
    let resumed = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(resumed.status, SubscriptionStatus::Active);
}

#[tokio::test]
async fn subscription_all_sites_failed_keeps_active_and_records_error() {
    let harness = Harness::new("sub-all-sites-failed", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = add_downloader(&harness, "qb-failed-sites").await;
    let failing_addr = spawn_rss_site(StatusCode::INTERNAL_SERVER_ERROR, String::new()).await;
    let site_id = add_rss_site(&harness, "FailSite", failing_addr).await;
    let id = harness
        .subscription_service
        .create(
            &admin,
            NewSubscription {
                site_ids: vec![site_id],
                ..new_subscription(admin.id, downloader_id, None, 300)
            },
        )
        .await
        .expect("subscription creates")
        .id;

    for _ in 0..12 {
        let before = omni_storage::unix_now();
        harness
            .subscription_service
            .check_due(id)
            .await
            .expect("all-sites-failed scheduled check completes");
        let current = harness
            .subscriptions
            .get_by_id(id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(current.status, SubscriptionStatus::Active);
        assert_eq!(
            current.last_error.as_deref(),
            Some("search_failed: all_sites_failed")
        );
        let delta = current.next_check_at - before;
        assert!(
            (300..=305).contains(&delta),
            "short interval must be kept on failure, got {delta}s"
        );
    }
}

#[tokio::test]
async fn subscription_partial_site_failure_with_empty_success_is_not_counted() {
    let harness = Harness::new("sub-partial-site-fail", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = add_downloader(&harness, "qb-partial-sites").await;
    let failing_addr = spawn_rss_site(StatusCode::INTERNAL_SERVER_ERROR, String::new()).await;
    let empty_feed = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Empty</title><link>http://mock.local/</link><description>empty</description></channel></rss>".to_owned();
    let empty_addr = spawn_rss_site(StatusCode::OK, empty_feed).await;
    let failing_id = add_rss_site(&harness, "FailSite", failing_addr).await;
    let empty_id = add_rss_site(&harness, "EmptySite", empty_addr).await;
    let id = harness
        .subscription_service
        .create(
            &admin,
            NewSubscription {
                site_ids: vec![failing_id, empty_id],
                ..new_subscription(admin.id, downloader_id, None, 300)
            },
        )
        .await
        .expect("subscription creates")
        .id;
    let outcome = harness
        .subscription_service
        .check_subscription(&admin, id)
        .await
        .expect("partial failure check succeeds");
    assert!(outcome.checked);
    assert_eq!(outcome.message, "no_candidates");
    assert_eq!(outcome.subscription.last_error, None);
    assert_eq!(outcome.subscription.status, SubscriptionStatus::Active);
}
