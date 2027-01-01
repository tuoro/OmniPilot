//! 存储层测试：订阅集数偏移与播放智能限速配置、账本仓储。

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

async fn assert_invalid_field(
    repo: &SubscriptionRepo,
    input: &NewSubscription,
    field: &str,
    phrase: &str,
) {
    let error = repo
        .create(input)
        .await
        .expect_err("invalid subscription rejected");
    let StorageError::InvalidData(message) = error else {
        panic!("{field}: expected invalid data: {error:?}");
    };
    assert!(message.starts_with(&format!("{field}: ")), "{message}");
    assert!(message.contains(phrase), "{message}");
}

#[tokio::test]
async fn episode_range_starts_after_positive_offset_and_validation_names_fields() {
    let (db, vault, _dir) = test_db("offset-range").await;
    let user = create_user(&db, &vault, "alice").await;
    let repo = SubscriptionRepo::new(db.pool().clone());

    let mut bad = new_subscription(user.id, "200", 12);
    bad.total_episodes = Some(12);
    assert_invalid_field(&repo, &bad, "total_episodes", "偏移").await;
    bad.total_episodes = Some(13);
    let valid = repo
        .create(&bad)
        .await
        .expect("total above offset is valid");
    bad.media_id = "202".to_owned();
    bad.episode_offset = -12;
    bad.total_episodes = Some(1);
    repo.create(&bad)
        .await
        .expect("negative offset still starts at one");

    let mut existing = new_subscription(user.id, "203", 0);
    existing.total_episodes = Some(12);
    let existing = repo.create(&existing).await.expect("create");
    let error = repo
        .update(existing.id, Some(user.id), &patch_offset(12))
        .await
        .expect_err("raising the offset cannot keep a shorter total");
    assert!(
        matches!(&error, StorageError::InvalidData(message) if message.starts_with("total_episodes: ")),
        "{error:?}"
    );
    let error = repo
        .update(
            valid.id,
            Some(user.id),
            &SubscriptionPatch {
                total_episodes: Some(Some(12)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("lowering the total below the offset is rejected");
    assert!(
        matches!(&error, StorageError::InvalidData(message) if message.starts_with("total_episodes: ")),
        "{error:?}"
    );

    let bad = new_subscription(user.id, "204", 2_001);
    assert_invalid_field(&repo, &bad, "episode_offset", "集数偏移").await;
    let mut max = new_subscription(user.id, "205", 0);
    max.total_episodes = Some(10_000);
    repo.create(&max).await.expect("max total accepted");
    let mut bad = new_subscription(user.id, "206", 0);
    bad.total_episodes = Some(10_001);
    assert_invalid_field(&repo, &bad, "total_episodes", "总集数").await;
    let mut bad = new_subscription(user.id, "207", 0);
    bad.downloaded_episodes = vec![0];
    assert_invalid_field(&repo, &bad, "downloaded_episodes", "集号").await;
}

#[tokio::test]
async fn identity_change_with_history_requires_downloaded_episodes() {
    let (db, vault, _dir) = test_db("identity-history").await;
    let user = create_user(&db, &vault, "alice").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let mut input = new_subscription(user.id, "101", 0);
    input.season = Some(1);
    input.downloaded_episodes = vec![2];
    let created = repo.create(&input).await.expect("create");

    let changes = [
        (
            "season",
            SubscriptionPatch {
                season: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        ),
        (
            "episode_offset",
            SubscriptionPatch {
                episode_offset: Some(-1),
                ..SubscriptionPatch::default()
            },
        ),
        (
            "media_type",
            SubscriptionPatch {
                media_type: Some(MediaType::Movie),
                season: Some(None),
                ..SubscriptionPatch::default()
            },
        ),
        (
            "media_source",
            SubscriptionPatch {
                media_source: Some("douban".to_owned()),
                ..SubscriptionPatch::default()
            },
        ),
        (
            "media_id",
            SubscriptionPatch {
                media_id: Some("202".to_owned()),
                ..SubscriptionPatch::default()
            },
        ),
    ];
    for (field, patch) in &changes {
        let error = repo
            .update(created.id, Some(user.id), patch)
            .await
            .expect_err("identity change with history must require downloaded_episodes");
        assert!(
            matches!(&error, StorageError::InvalidData(_)),
            "{field}: {error:?}"
        );
        let StorageError::InvalidData(message) = error else {
            unreachable!("checked above");
        };
        assert!(
            message.starts_with("downloaded_episodes: "),
            "{field}: {message}"
        );
        for phrase in [
            "新的一季没下过就提交空列表",
            "旧记录仍然算数就原样提交",
            "偏移填错了就按新偏移换算",
        ] {
            assert!(message.contains(phrase), "{field}: {message}");
        }
        let fetched = repo
            .get_by_id(created.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(
            fetched, created,
            "{field}: rejected patch must not change record"
        );
    }

    let unchanged = repo
        .update(
            created.id,
            Some(user.id),
            &SubscriptionPatch {
                media_type: Some(MediaType::Tv),
                media_source: Some(" TMDB ".to_owned()),
                media_id: Some(" 101 ".to_owned()),
                season: Some(Some(1)),
                episode_offset: Some(0),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("unchanged identity values pass")
        .expect("exists");
    assert_eq!(unchanged.media_type, MediaType::Tv);
    assert_eq!(unchanged.media_source, "tmdb");
    assert_eq!(unchanged.media_id, "101");
    assert_eq!(unchanged.season, Some(1));
    assert_eq!(unchanged.episode_offset, 0);
    assert_eq!(unchanged.downloaded_episodes, vec![2]);

    let mut empty_input = new_subscription(user.id, "102", 0);
    empty_input.season = Some(1);
    let empty = repo.create(&empty_input).await.expect("create empty");
    let updated = repo
        .update(
            empty.id,
            Some(user.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                media_id: Some("103".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("identity change with empty history")
        .expect("exists");
    assert_eq!(updated.season, Some(2));
    assert_eq!(updated.media_id, "103");

    let converted = repo
        .update(
            created.id,
            Some(user.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                downloaded_episodes: Some(Vec::new()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("identity change with explicit history")
        .expect("exists");
    assert_eq!(converted.season, Some(2));
    assert!(converted.downloaded_episodes.is_empty());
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
    let message = error.to_string();
    assert!(message.contains("999999"), "{message}");
    assert!(message.contains("不存在"), "{message}");

    let deduplicated = repo
        .update_config(&PlaybackThrottleConfigPatch {
            downloader_ids: Some(vec![downloader_id, downloader_id]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("duplicate ids normalized");
    assert_eq!(deduplicated.downloader_ids, vec![downloader_id]);

    let too_many = repo
        .update_config(&PlaybackThrottleConfigPatch {
            downloader_ids: Some(vec![downloader_id; 65]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect_err("more than 64 ids rejected in write path");
    assert!(
        matches!(too_many, StorageError::InvalidData(_)),
        "{too_many:?}"
    );

    let disabled_floor = repo
        .update_config(&PlaybackThrottleConfigPatch {
            enabled: Some(false),
            total_upload_kib: Some(1_000),
            min_upload_floor_kib: Some(2_000),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect_err("floor above total rejected even while disabled");
    assert!(
        disabled_floor
            .to_string()
            .contains("min_upload_floor_kib 必须不大于 total_upload_kib"),
        "{disabled_floor}"
    );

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
    assert_eq!(
        updated.updated_at,
        repo.get_config().await.expect("config read").updated_at,
        "update_config must return the timestamp it wrote"
    );
    let later = repo
        .update_config(&PlaybackThrottleConfigPatch {
            total_upload_kib: Some(12_000),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("second config update");
    assert!(later.updated_at > updated.updated_at);
    assert_eq!(
        later.updated_at,
        repo.get_config().await.expect("config read").updated_at
    );

    let mut state = PlaybackThrottleState::new(downloader_id);
    state.endpoint = "http://127.0.0.1:18080".to_owned();
    state.ledgers[0] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 500_000,
            enabled: true,
        }),
        written: vec![300_000],
    };
    state.ledgers[1] = ThrottleLedger {
        baseline: Some(SpeedLimit {
            bytes: 800_000,
            enabled: false,
        }),
        written: vec![400_000],
    };
    repo.save_state(&state).await.expect("save state");
    let stored = repo
        .get_state(downloader_id)
        .await
        .expect("get state")
        .expect("exists");
    assert_eq!(stored, state);
    assert_eq!(repo.list_states().await.expect("list").len(), 1);

    state.ledgers[1].written = vec![400_000, 200_000];
    repo.save_state(&state).await.expect("update state");
    let stored = repo
        .get_state(downloader_id)
        .await
        .expect("get state")
        .expect("exists");
    assert_eq!(stored.ledgers[1].written, vec![400_000, 200_000]);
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

#[tokio::test]
async fn stale_downloader_id_does_not_block_unrelated_config_patch() {
    let (db, vault, _dir) = test_db("throttle-stale-id").await;
    let downloader_id = create_downloader(&db, &vault, "qb-stale").await;
    let repo = PlaybackThrottleRepo::new(db.pool().clone());
    repo.update_config(&PlaybackThrottleConfigPatch {
        downloader_ids: Some(vec![downloader_id]),
        ..PlaybackThrottleConfigPatch::default()
    })
    .await
    .expect("config stores downloader");
    assert!(
        DownloaderRepo::new(db.pool().clone(), vault.clone())
            .delete(downloader_id)
            .await
            .expect("delete downloader")
    );
    let updated = repo
        .update_config(&PlaybackThrottleConfigPatch {
            enabled: Some(true),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect("unrelated patch must not validate stale id");
    assert!(updated.enabled);
    assert_eq!(updated.downloader_ids, vec![downloader_id]);
    let error = repo
        .update_config(&PlaybackThrottleConfigPatch {
            downloader_ids: Some(vec![downloader_id]),
            ..PlaybackThrottleConfigPatch::default()
        })
        .await
        .expect_err("newly submitted unknown id is still rejected");
    assert!(error.to_string().contains("不存在"));
}

async fn read_observed_sync_levels(database: &Database) -> (Vec<i64>, i64) {
    let write_pool_level: i64 = sqlx::query_scalar("PRAGMA synchronous")
        .fetch_one(database.write_pool())
        .await
        .expect("query write pool synchronous mode");
    let committed_probe_levels: Vec<i64> =
        sqlx::query_scalar("SELECT sync_level FROM sync_observation ORDER BY id")
            .fetch_all(database.read_pool())
            .await
            .expect("query recorded commit synchronous modes");
    (committed_probe_levels, write_pool_level)
}

#[tokio::test]
async fn throttle_ledger_commit_uses_full_and_pool_remains_normal_on_error_and_cancel() {
    let (database, credential_vault, temp_dir) = test_db("ledger-full-sync").await;
    let downloader_id = create_downloader(&database, &credential_vault, "qb-sync").await;
    let throttle_repo = PlaybackThrottleRepo::new(database.pools());
    let expected_ledger = PlaybackThrottleState::new(downloader_id);

    for (setup_label, sql) in [
        ("enable trusted triggers", "PRAGMA trusted_schema = ON"),
        (
            "create probe table",
            "CREATE TABLE sync_observation (id INTEGER PRIMARY KEY, sync_level INTEGER NOT NULL)",
        ),
        (
            "create synchronous probe trigger",
            "CREATE TRIGGER record_ledger_sync BEFORE INSERT ON playback_throttle_state BEGIN \
             INSERT INTO sync_observation (sync_level) SELECT synchronous FROM pragma_synchronous; END",
        ),
    ] {
        sqlx::query(sql)
            .execute(database.write_pool())
            .await
            .expect(setup_label);
    }

    throttle_repo
        .save_state(&expected_ledger)
        .await
        .expect("durable ledger save");
    assert_eq!(read_observed_sync_levels(&database).await, (vec![2], 1));
    assert_eq!(
        throttle_repo
            .get_state(downloader_id)
            .await
            .expect("read saved ledger"),
        Some(expected_ledger.clone())
    );

    let mut missing_parent_ledger = expected_ledger.clone();
    missing_parent_ledger.downloader_id += 100_000;
    assert!(
        throttle_repo
            .save_state(&missing_parent_ledger)
            .await
            .is_err()
    );
    assert_eq!(read_observed_sync_levels(&database).await, (vec![2], 1));

    let database_path_url = format!("sqlite://{}", temp_dir.path.join("omnipilot.db").display());
    let external_pool = sqlx::SqlitePool::connect(&database_path_url)
        .await
        .expect("open second pool to hold writer lock");
    let external_lock_tx = external_pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .expect("acquire external SQLite write lock");
    let save_pool = database.pools();
    let cancelled_ledger = expected_ledger.clone();
    let blocked_save_handle = tokio::spawn(async move {
        PlaybackThrottleRepo::new(save_pool)
            .save_state(&cancelled_ledger)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        !blocked_save_handle.is_finished(),
        "save should still wait on external write lock"
    );
    blocked_save_handle.abort();
    let _ = blocked_save_handle.await;
    external_lock_tx
        .rollback()
        .await
        .expect("release external write lock");
    external_pool.close().await;
    assert_eq!(read_observed_sync_levels(&database).await, (vec![2], 1));

    throttle_repo
        .save_state(&expected_ledger)
        .await
        .expect("later ledger save after cancel");
    assert_eq!(read_observed_sync_levels(&database).await, (vec![2, 2], 1));
}
