//! PR C 存储层测试：订阅集数偏移/退避字段与播放智能限速配置/状态仓储。

use std::sync::atomic::{AtomicU64, Ordering};

use omni_core::MediaType;
use omni_storage::{
    CredentialVault, Database, DownloaderKind, DownloaderPathMapping, DownloaderRepo,
    NewDownloader, NewSubscription, NewUser, PlaybackThrottleConfigPatch, PlaybackThrottleRepo,
    StorageError, SubscriptionPatch, SubscriptionRepo, SubscriptionStatus, ThrottleOriginalLimits,
    UserRepo,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-storage-prc-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

async fn test_db(label: &str) -> (Database, CredentialVault, TempDir) {
    let dir = TempDir::new(label);
    let db_path = dir.path.join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("database initializes");
    let vault = CredentialVault::generate().expect("vault generates");
    database
        .migrate_credentials(&vault)
        .await
        .expect("credentials migrate");
    (database, vault, dir)
}

async fn create_user(db: &Database, vault: &CredentialVault, name: &str) -> omni_storage::User {
    let users = UserRepo::new(db.pool().clone(), vault.clone());
    users
        .create(&NewUser {
            name: name.to_owned(),
            email: None,
            hashed_password: None,
            is_active: true,
            is_superuser: false,
            avatar: None,
            is_otp: false,
            otp_secret: None,
        })
        .await
        .expect("user creates")
}

fn new_subscription(user_id: i64, media_id: &str, offset: i64) -> NewSubscription {
    NewSubscription {
        user_id,
        title: "Show".to_owned(),
        media_type: MediaType::Tv,
        media_source: "tmdb".to_owned(),
        media_id: media_id.to_owned(),
        year: Some(2024),
        season: Some(2),
        episode_offset: offset,
        total_episodes: None,
        downloaded_episodes: Vec::new(),
        quality_filter: None,
        resolution_filter: None,
        site_ids: Vec::new(),
        downloader_id: None,
        save_path: None,
        status: SubscriptionStatus::Active,
        check_interval_secs: 300,
        next_check_at: Some(1),
        priority_profile_id: None,
    }
}

fn patch_offset(offset: i64) -> SubscriptionPatch {
    SubscriptionPatch {
        title: None,
        media_type: None,
        media_source: None,
        media_id: None,
        year: None,
        season: None,
        episode_offset: Some(offset),
        total_episodes: None,
        downloaded_episodes: None,
        quality_filter: None,
        resolution_filter: None,
        site_ids: None,
        downloader_id: None,
        save_path: None,
        priority_profile_id: None,
        status: None,
        check_interval_secs: None,
        last_checked_at: None,
        next_check_at: None,
        last_error: None,
    }
}

#[tokio::test]
async fn episode_offset_round_trip_and_range_validation() {
    let (db, vault, _dir) = test_db("offset").await;
    let user = create_user(&db, &vault, "alice").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let created = repo
        .create(&new_subscription(user.id, "100", -12))
        .await
        .expect("create");
    assert_eq!(created.episode_offset, -12);
    assert_eq!(created.consecutive_failures, 0);
    assert_eq!(created.next_retry_at, None);

    let updated = repo
        .update(created.id, Some(user.id), &patch_offset(2_000))
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.episode_offset, 2_000);
    let updated = repo
        .update(updated.id, Some(user.id), &patch_offset(-2_000))
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.episode_offset, -2_000);

    for invalid in [2_001_i64, -2_001, i64::MAX, i64::MIN] {
        let error = repo
            .create(&new_subscription(
                user.id,
                &format!("bad-{invalid}"),
                invalid,
            ))
            .await
            .expect_err("out of range create rejected");
        assert!(matches!(error, StorageError::InvalidData(_)), "{error:?}");
        let error = repo
            .update(updated.id, Some(user.id), &patch_offset(invalid))
            .await
            .expect_err("out of range patch rejected");
        assert!(matches!(error, StorageError::InvalidData(_)), "{error:?}");
    }
    let fetched = repo
        .get_by_id(updated.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(fetched.episode_offset, -2_000);
}

#[tokio::test]
async fn consecutive_failures_backoff_terminal_state_and_reset() {
    let (db, vault, _dir) = test_db("retry").await;
    let user = create_user(&db, &vault, "bob").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let mut record = repo
        .create(&new_subscription(user.id, "200", 0))
        .await
        .expect("create");
    let mut expected_delays = vec![60_i64, 120, 240, 480, 960, 1_920, 3_600, 3_600, 3_600];
    for (index, delay) in expected_delays.drain(..).enumerate() {
        let now = 10_000 + index as i64 * 100;
        let updated = repo
            .record_check_failure(
                record.id,
                user.id,
                record.updated_at,
                "search_failed",
                10,
                now,
            )
            .await
            .expect("record failure")
            .expect("cas hit");
        assert_eq!(updated.consecutive_failures, index as i64 + 1);
        assert_eq!(updated.next_retry_at, Some(now + delay));
        assert_eq!(updated.next_check_at, now + delay);
        assert_eq!(updated.status, SubscriptionStatus::Active);
        record = updated;
    }
    // 旧 updated_at 的失败记录不得覆盖（CAS）。
    let stale = repo
        .record_check_failure(
            record.id,
            user.id,
            record.updated_at - 1,
            "stale",
            10,
            20_000,
        )
        .await
        .expect("stale");
    assert!(stale.is_none());

    // 第 10 次失败进入 paused 终态。
    let terminal = repo
        .record_check_failure(
            record.id,
            user.id,
            record.updated_at,
            "search_failed",
            10,
            30_000,
        )
        .await
        .expect("terminal")
        .expect("cas hit");
    assert_eq!(terminal.consecutive_failures, 10);
    assert_eq!(terminal.status, SubscriptionStatus::Paused);
    assert_eq!(terminal.next_retry_at, Some(30_000 + 3_600));
    assert!(
        terminal
            .last_error
            .as_deref()
            .is_some_and(|message| message.contains("max_consecutive_failures")),
        "{:?}",
        terminal.last_error
    );

    // 暂停后不再接受失败记录 CAS。
    let after_pause = repo
        .record_check_failure(
            terminal.id,
            user.id,
            terminal.updated_at,
            "search_failed",
            10,
            31_000,
        )
        .await
        .expect("after pause");
    assert!(after_pause.is_none());

    // resume 清零失败计数并立即进入调度窗口。
    let resumed = repo
        .resume(terminal.id, Some(user.id))
        .await
        .expect("resume")
        .expect("exists");
    assert_eq!(resumed.status, SubscriptionStatus::Active);
    assert_eq!(resumed.consecutive_failures, 0);
    assert_eq!(resumed.next_retry_at, None);

    // 再次失败后 reset_backoff 清零并立即重试。
    let failed = repo
        .record_check_failure(resumed.id, user.id, resumed.updated_at, "oops", 10, 40_000)
        .await
        .expect("fail")
        .expect("cas hit");
    assert_eq!(failed.consecutive_failures, 1);
    let reset = repo
        .reset_backoff(failed.id, Some(user.id))
        .await
        .expect("reset")
        .expect("exists");
    assert_eq!(reset.consecutive_failures, 0);
    assert_eq!(reset.next_retry_at, None);
    assert_eq!(reset.next_check_at, omni_storage::unix_now());
    // 其它用户无法重置。
    let other = repo
        .reset_backoff(reset.id, Some(999))
        .await
        .expect("other");
    assert!(other.is_none());
}

async fn create_downloader(db: &Database, vault: &CredentialVault, name: &str) -> i64 {
    let repo = DownloaderRepo::new(db.pool().clone(), vault.clone());
    repo.create(&NewDownloader {
        name: name.to_owned(),
        kind: DownloaderKind::Qbittorrent,
        base_url: "http://127.0.0.1:18080".to_owned(),
        username: Some("admin".to_owned()),
        password: Some("secret".to_owned()),
        default_save_path: None,
        default_category: None,
        default_tags: Vec::new(),
        path_mappings: Vec::<DownloaderPathMapping>::new(),
        is_default: false,
        is_active: true,
        timeout_secs: 10,
    })
    .await
    .expect("downloader creates")
    .id
}

#[tokio::test]
async fn playback_throttle_config_defaults_validation_and_state_lifecycle() {
    let (db, vault, _dir) = test_db("throttle").await;
    let downloader_id = create_downloader(&db, &vault, "qb").await;
    let repo = PlaybackThrottleRepo::new(db.pool().clone());
    let config = repo.get_config().await.expect("config");
    assert!(!config.enabled, "default must be disabled");
    assert_eq!(config.total_upload_kbps, 0);
    assert_eq!(config.wan_safety_factor, 1.5);
    assert_eq!(config.min_upload_floor_kbps, 256);
    assert!(!config.lan_pause_downloading);
    assert_eq!(config.cooldown_secs, 45);
    assert!(config.downloader_ids.is_empty());

    // 非法范围拒绝。
    for patch in [
        PlaybackThrottleConfigPatch {
            wan_safety_factor: Some(0.99),
            ..PlaybackThrottleConfigPatch::default()
        },
        PlaybackThrottleConfigPatch {
            wan_safety_factor: Some(3.01),
            ..PlaybackThrottleConfigPatch::default()
        },
        PlaybackThrottleConfigPatch {
            cooldown_secs: Some(4),
            ..PlaybackThrottleConfigPatch::default()
        },
        PlaybackThrottleConfigPatch {
            cooldown_secs: Some(601),
            ..PlaybackThrottleConfigPatch::default()
        },
        PlaybackThrottleConfigPatch {
            min_upload_floor_kbps: Some(0),
            ..PlaybackThrottleConfigPatch::default()
        },
        PlaybackThrottleConfigPatch {
            downloader_ids: Some(vec![999_999]),
            ..PlaybackThrottleConfigPatch::default()
        },
        PlaybackThrottleConfigPatch {
            enabled: Some(true),
            total_upload_kbps: Some(1_000),
            min_upload_floor_kbps: Some(2_000),
            ..PlaybackThrottleConfigPatch::default()
        },
    ] {
        let error = repo
            .update_config(&patch)
            .await
            .expect_err("invalid rejected");
        assert!(matches!(error, StorageError::InvalidData(_)), "{error:?}");
    }

    let updated = repo
        .update_config(&PlaybackThrottleConfigPatch {
            enabled: Some(true),
            total_upload_kbps: Some(10_000),
            wan_safety_factor: Some(1.5),
            min_upload_floor_kbps: Some(256),
            lan_pause_downloading: Some(true),
            cooldown_secs: Some(45),
            downloader_ids: Some(vec![downloader_id]),
        })
        .await
        .expect("config update");
    assert!(updated.enabled);
    assert_eq!(updated.downloader_ids, vec![downloader_id]);

    let original = ThrottleOriginalLimits {
        download_limit_bytes: 1_000_000,
        download_limit_enabled: true,
        upload_limit_bytes: 500_000,
        upload_limit_enabled: true,
    };
    let active = repo
        .begin_active(downloader_id, &original, 100)
        .await
        .expect("begin active");
    assert!(active.active);
    assert_eq!(active.orig_up_limit_bytes, Some(500_000));
    // 已 active 时再次 begin_active 绝不覆盖原始保存值。
    let other_original = ThrottleOriginalLimits {
        download_limit_bytes: 0,
        download_limit_enabled: false,
        upload_limit_bytes: 0,
        upload_limit_enabled: false,
    };
    let preserved = repo
        .begin_active(downloader_id, &other_original, 200)
        .await
        .expect("begin active again");
    assert_eq!(preserved.orig_up_limit_bytes, Some(500_000));
    assert_eq!(preserved.orig_dl_limit_bytes, Some(1_000_000));

    let applied = repo
        .update_applied(downloader_id, Some(300_000), &["HASH-A".to_owned()], 300)
        .await
        .expect("update applied")
        .expect("exists");
    assert_eq!(applied.applied_up_limit_bytes, Some(300_000));
    assert_eq!(applied.paused_hashes, vec!["HASH-A".to_owned()]);

    let verified = repo
        .update_verification(
            downloader_id,
            350_000,
            false,
            Some("throughput_exceeds_limit"),
            400,
        )
        .await
        .expect("verify")
        .expect("exists");
    assert_eq!(verified.last_verification_ok, Some(false));
    assert_eq!(
        verified.last_diagnostic.as_deref(),
        Some("throughput_exceeds_limit")
    );

    assert!(repo.clear_active(downloader_id, 500).await.expect("clear"));
    let cleared = repo
        .get_state(downloader_id)
        .await
        .expect("get state")
        .expect("exists");
    assert!(!cleared.active);
    assert_eq!(cleared.orig_up_limit_bytes, None);
    assert_eq!(cleared.applied_up_limit_bytes, None);
    assert!(cleared.paused_hashes.is_empty());
    assert_eq!(cleared.last_verification_ok, Some(false));
}
