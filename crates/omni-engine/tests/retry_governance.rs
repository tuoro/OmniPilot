//! PR C 订阅巡检失败退避/终态治理引擎测试。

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

#[tokio::test]
async fn subscription_check_failures_backoff_pause_and_manual_reset() {
    let harness = Harness::new("prc-retry-gov", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = harness
        .downloaders
        .create(&NewDownloader {
            name: "qb-retry".to_owned(),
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
        .id;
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
            NewSubscription {
                user_id: admin.id,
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
                check_interval_secs: 300,
                next_check_at: Some(1),
                priority_profile_id: Some(profile.id),
            },
        )
        .await
        .expect("subscription creates");
    // 破坏落库规则 JSON，触发 priority_profile_unavailable 检查失败。
    sqlx::query("UPDATE priority_profiles SET rules_json = ? WHERE id = ?")
        .bind("not valid json")
        .bind(profile.id)
        .execute(harness.db.pool())
        .await
        .expect("corrupt rules");

    let mut expected_delays = [60_i64, 120, 240, 480, 960, 1_920, 3_600, 3_600, 3_600];
    for (index, delay) in expected_delays.iter_mut().enumerate() {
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
        assert_eq!(current.consecutive_failures, index as i64 + 1);
        assert_eq!(current.status, SubscriptionStatus::Active);
        let retry_at = current.next_retry_at.expect("next_retry_at set");
        assert_eq!(current.next_check_at, retry_at);
        let delta = retry_at - before;
        assert!(
            delta >= *delay && delta <= *delay + 5,
            "failure {} expected ~{delay}s backoff, got {delta}s",
            index + 1
        );
        assert!(
            current
                .last_error
                .as_deref()
                .is_some_and(|error| !error.is_empty()),
            "failure error recorded"
        );
    }

    // 第 10 次失败转入 paused 终态。
    harness
        .subscription_service
        .check_due(record.id)
        .await
        .expect("10th failure");
    let terminal = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(terminal.consecutive_failures, 10);
    assert_eq!(terminal.status, SubscriptionStatus::Paused);
    assert!(
        terminal
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("max_consecutive_failures")),
        "{:?}",
        terminal.last_error
    );
    // 终态不再被定时检查重复执行（不会继续增加失败计数）。
    harness
        .subscription_service
        .check_due(record.id)
        .await
        .expect("paused check_due is no-op");
    let still = harness
        .subscriptions
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(still.consecutive_failures, 10);

    // 手动检查暂停订阅保持 409 冲突语义。
    let conflict = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect_err("paused manual check conflicts");
    assert!(matches!(conflict, omni_engine::SubscribeError::Conflict(_)));

    // resume 重置退避并立刻进入调度窗口。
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
    assert_eq!(resumed.consecutive_failures, 0);
    assert_eq!(resumed.next_retry_at, None);

    // 手动检查在失败前重置退避：重新从 1 次失败开始。
    let manual = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("manual check");
    assert_eq!(manual.subscription.consecutive_failures, 1);
    assert!(manual.subscription.next_retry_at.is_some());

    // 修复规则后检查成功，自动清零失败计数与 next_retry_at。
    sqlx::query("UPDATE priority_profiles SET rules_json = ? WHERE id = ?")
        .bind(r#"{"filter":{"resolutions":["720p"]},"weights":{},"custom_rules":[]}"#)
        .bind(profile.id)
        .execute(harness.db.pool())
        .await
        .expect("restore rules");
    let recovered = harness
        .subscription_service
        .check_subscription(&admin, record.id)
        .await
        .expect("successful manual check");
    assert_eq!(recovered.subscription.consecutive_failures, 0);
    assert_eq!(recovered.subscription.next_retry_at, None);
    assert_eq!(recovered.subscription.last_error, None);
    assert_eq!(recovered.subscription.status, SubscriptionStatus::Active);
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

async fn subscription_for_sites(
    harness: &Harness,
    admin: &omni_storage::User,
    downloader_id: i64,
    site_ids: Vec<i64>,
) -> i64 {
    harness
        .subscription_service
        .create(
            admin,
            NewSubscription {
                user_id: admin.id,
                title: "Show".to_owned(),
                media_type: MediaType::Tv,
                media_source: "tmdb".to_owned(),
                media_id: "999".to_owned(),
                year: Some(2024),
                season: Some(2),
                episode_offset: 0,
                total_episodes: Some(2),
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids,
                downloader_id: Some(downloader_id),
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 300,
                next_check_at: None,
                priority_profile_id: None,
            },
        )
        .await
        .expect("subscription creates")
        .id
}

#[tokio::test]
async fn subscription_all_sites_failed_backs_off_to_terminal_pause() {
    let harness = Harness::new("sub-all-sites-failed", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = harness
        .downloaders
        .create(&NewDownloader {
            name: "qb-failed-sites".to_owned(),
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
        .id;
    let failing_addr = spawn_rss_site(StatusCode::INTERNAL_SERVER_ERROR, String::new()).await;
    let site_id = add_rss_site(&harness, "FailSite", failing_addr).await;
    let id = subscription_for_sites(&harness, &admin, downloader_id, vec![site_id]).await;

    for index in 0..9 {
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
        assert_eq!(current.consecutive_failures, index + 1);
        assert_eq!(current.status, SubscriptionStatus::Active);
        assert_eq!(
            current.last_error.as_deref(),
            Some("search_failed: all_sites_failed")
        );
        assert!(current.next_retry_at.is_some(), "backoff scheduled");
    }
    harness
        .subscription_service
        .check_due(id)
        .await
        .expect("10th scheduled failure");
    let terminal = harness
        .subscriptions
        .get_by_id(id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(terminal.consecutive_failures, 10);
    assert_eq!(terminal.status, SubscriptionStatus::Paused);
    assert!(
        terminal
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("max_consecutive_failures")),
        "{:?}",
        terminal.last_error
    );
}

#[tokio::test]
async fn subscription_partial_site_failure_with_empty_success_is_not_counted() {
    let harness = Harness::new("sub-partial-site-fail", ScraperConfig::default()).await;
    let admin = harness.admin().await;
    let downloader_id = harness
        .downloaders
        .create(&NewDownloader {
            name: "qb-partial-sites".to_owned(),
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
        .id;
    let failing_addr = spawn_rss_site(StatusCode::INTERNAL_SERVER_ERROR, String::new()).await;
    let empty_feed = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Empty</title><link>http://mock.local/</link><description>empty</description></channel></rss>".to_owned();
    let empty_addr = spawn_rss_site(StatusCode::OK, empty_feed).await;
    let failing_id = add_rss_site(&harness, "FailSite", failing_addr).await;
    let empty_id = add_rss_site(&harness, "EmptySite", empty_addr).await;
    let id =
        subscription_for_sites(&harness, &admin, downloader_id, vec![failing_id, empty_id]).await;
    let outcome = harness
        .subscription_service
        .check_subscription(&admin, id)
        .await
        .expect("partial failure check succeeds");
    assert!(outcome.checked);
    assert_eq!(outcome.message, "no_candidates");
    assert_eq!(outcome.subscription.consecutive_failures, 0);
    assert_eq!(outcome.subscription.next_retry_at, None);
    assert_eq!(outcome.subscription.last_error, None);
    assert_eq!(outcome.subscription.status, SubscriptionStatus::Active);
}
