//! PR C 存储层测试：订阅集数偏移/退避字段与播放智能限速配置/状态仓储。

use std::sync::atomic::{AtomicU64, Ordering};

use omni_core::{MediaType, SpeedLimit};
use omni_storage::{
    CredentialVault, Database, DownloaderKind, DownloaderPathMapping, DownloaderRepo,
    NewDownloader, NewSubscription, NewUser, PlaybackThrottleConfigPatch, PlaybackThrottleRepo,
    PlaybackThrottleState, StorageError, SubscriptionPatch, SubscriptionRepo, SubscriptionStatus,
    ThrottleLedger, UserRepo,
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
async fn episode_offset_change_remaps_downloaded_episodes() {
    struct Step {
        offset: Option<i64>,
        downloaded: Option<&'static [u32]>,
        expected: &'static [u32],
    }
    struct Case {
        name: &'static str,
        initial_offset: i64,
        initial_downloaded: &'static [u32],
        steps: &'static [Step],
    }
    let cases = [
        Case {
            name: "negative offset shifts episodes down",
            initial_offset: 0,
            initial_downloaded: &[13],
            steps: &[Step {
                offset: Some(-12),
                downloaded: None,
                expected: &[1],
            }],
        },
        Case {
            name: "positive offset shifts episodes up",
            initial_offset: 0,
            initial_downloaded: &[1],
            steps: &[Step {
                offset: Some(12),
                downloaded: None,
                expected: &[13],
            }],
        },
        Case {
            name: "episodes shifted below one are dropped",
            initial_offset: 0,
            initial_downloaded: &[1, 2, 13],
            steps: &[Step {
                offset: Some(-12),
                downloaded: None,
                expected: &[1],
            }],
        },
        Case {
            name: "episodes shifted above MAX_EPISODE_NUMBER are dropped",
            initial_offset: 0,
            initial_downloaded: &[1, 9_999, 10_000],
            steps: &[Step {
                offset: Some(12),
                downloaded: None,
                expected: &[13],
            }],
        },
        Case {
            name: "explicit downloaded episodes win over remapping",
            initial_offset: 0,
            initial_downloaded: &[13],
            steps: &[Step {
                offset: Some(-12),
                downloaded: Some(&[5]),
                expected: &[5],
            }],
        },
        Case {
            name: "unchanged offset leaves downloaded episodes untouched",
            initial_offset: 0,
            initial_downloaded: &[13],
            steps: &[Step {
                offset: Some(0),
                downloaded: None,
                expected: &[13],
            }],
        },
        Case {
            name: "offset changed away and back restores episodes",
            initial_offset: 0,
            initial_downloaded: &[13],
            steps: &[
                Step {
                    offset: Some(-12),
                    downloaded: None,
                    expected: &[1],
                },
                Step {
                    offset: Some(0),
                    downloaded: None,
                    expected: &[13],
                },
            ],
        },
    ];

    let (db, vault, _dir) = test_db("offset-remap").await;
    let user = create_user(&db, &vault, "alice").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    for (index, case) in cases.into_iter().enumerate() {
        let mut input = new_subscription(user.id, &format!("remap-{index}"), case.initial_offset);
        input.downloaded_episodes = case.initial_downloaded.to_vec();
        let mut record = repo.create(&input).await.expect("create");
        for step in case.steps {
            let patch = SubscriptionPatch {
                episode_offset: step.offset,
                downloaded_episodes: step.downloaded.map(<[u32]>::to_vec),
                ..SubscriptionPatch::default()
            };
            record = repo
                .update(record.id, Some(user.id), &patch)
                .await
                .expect("update")
                .expect("exists");
            assert_eq!(
                record.downloaded_episodes, step.expected,
                "{}: offset={:?}",
                case.name, step.offset
            );
        }
    }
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
    assert_eq!(config.total_upload_kib, 0);
    assert_eq!(config.wan_safety_factor, 1.5);
    assert_eq!(config.min_upload_floor_kib, 256);
    assert_eq!(config.lan_download_limit_kib, 0);
    assert_eq!(config.cooldown_secs, 45);
    assert!(config.downloader_ids.is_empty());

    // 只有显式传入的下载器编号存在性由存储层校验。
    let error = repo
        .update_config(&PlaybackThrottleConfigPatch {
            downloader_ids: Some(vec![999_999]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect_err("unknown explicit downloader rejected");
    assert!(matches!(error, StorageError::InvalidData(_)), "{error:?}");

    let updated = repo
        .update_config(&PlaybackThrottleConfigPatch {
            enabled: Some(true),
            total_upload_kib: Some(10_000),
            wan_safety_factor: Some(1.5),
            min_upload_floor_kib: Some(256),
            lan_download_limit_kib: Some(0),
            cooldown_secs: Some(45),
            downloader_ids: Some(vec![downloader_id]),
        })
        .await
        .expect("config update");
    assert!(updated.enabled);
    assert_eq!(updated.downloader_ids, vec![downloader_id]);

    let mut state = PlaybackThrottleState::new(downloader_id);
    state.ledgers[0] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 500_000,
            enabled: true,
        }),
        target: Some(300_000),
        applied: Some(300_000),
    };
    state.ledgers[1] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 800_000,
            enabled: false,
        }),
        target: Some(400_000),
        applied: Some(400_000),
    };
    repo.save_state(&state).await.expect("save state");
    let stored = repo
        .get_state(downloader_id)
        .await
        .expect("get state")
        .expect("exists");
    assert_eq!(stored, state);
    assert_eq!(repo.list_states().await.expect("list").len(), 1);

    state.ledgers[1].target = Some(200_000);
    state.ledgers[1].applied = Some(200_000);
    repo.save_state(&state).await.expect("update state");
    let stored = repo
        .get_state(downloader_id)
        .await
        .expect("get state")
        .expect("exists");
    assert_eq!(stored.ledgers[1].target, Some(200_000));
    assert_eq!(
        stored.ledgers[1].baseline.map(|limit| limit.enabled),
        Some(false)
    );

    assert!(repo.delete_state(downloader_id).await.expect("delete"));
    assert!(repo.get_state(downloader_id).await.expect("get").is_none());
    assert!(
        !repo
            .delete_state(downloader_id)
            .await
            .expect("delete again")
    );
    assert!(repo.list_states().await.expect("list").is_empty());
}
