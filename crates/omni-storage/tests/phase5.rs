//! Phase 5 存储层集成测试：迁移、AEAD 加密与篡改 fail-closed、订阅唯一冲突与级联删除。

use std::sync::atomic::{AtomicU64, Ordering};

use omni_core::MediaType;
use omni_storage::{
    CredentialVault, Database, MediaServerKind, MediaServerPatch, MediaServerRepo, NewMediaServer,
    NewSubscription, NewTransferRecord, NewUser, NewWatchDirectory, OverwriteMode, StorageError,
    SubscriptionPatch, SubscriptionRepo, SubscriptionStatus, TransferMode, TransferRecordPatch,
    TransferRecordRepo, TransferStatus, UserRepo, WatchDirectoryPatch, WatchDirectoryRepo,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-storage-p5-{}-{label}-{id}",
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

fn new_server(name: &str) -> NewMediaServer {
    NewMediaServer {
        name: name.to_owned(),
        kind: MediaServerKind::Emby,
        base_url: "http://127.0.0.1:8096".to_owned(),
        api_key: Some("super-secret-api-key".to_owned()),
        is_active: true,
        timeout_secs: 15,
    }
}

#[tokio::test]
async fn migration_creates_phase5_tables_and_encrypts_api_key() {
    let (db, vault, _dir) = test_db("migration").await;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN \
         ('media_servers','watch_directories','transfer_records','subscriptions') ORDER BY name",
    )
    .fetch_all(db.pool())
    .await
    .expect("tables query");
    assert_eq!(
        tables,
        vec![
            "media_servers",
            "subscriptions",
            "transfer_records",
            "watch_directories"
        ]
    );
    let index: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'ux_subscriptions_active'",
    )
    .fetch_optional(db.pool())
    .await
    .expect("index query");
    assert_eq!(index.as_deref(), Some("ux_subscriptions_active"));

    let repo = MediaServerRepo::new(db.pool().clone(), vault.clone());
    let created = repo.create(&new_server("Emby Home")).await.expect("create");
    assert_eq!(created.api_key.as_deref(), Some("super-secret-api-key"));
    let raw: String = sqlx::query_scalar("SELECT api_key FROM media_servers WHERE id = ?")
        .bind(created.id)
        .fetch_one(db.pool())
        .await
        .expect("raw api key");
    assert!(
        raw.starts_with("enc:v1:"),
        "api_key must be encrypted at rest"
    );
    assert!(!raw.contains("super-secret-api-key"));
    // AAD 精确绑定表/列/行号。
    let aad = CredentialVault::field_aad("media_servers", "api_key", created.id);
    assert_eq!(
        vault.decrypt(&raw, &aad).expect("aad decrypts"),
        "super-secret-api-key"
    );
    assert!(
        vault
            .decrypt(
                &raw,
                &CredentialVault::field_aad("media_servers", "api_key", 999)
            )
            .is_err()
    );

    // 序列化与 Debug 统一脱敏。
    let json = serde_json::to_value(&created).expect("serializes");
    assert_eq!(json["api_key"], "[REDACTED]");
    let debug = format!("{created:?}");
    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains("super-secret-api-key"));

    // 名称不区分大小写唯一。
    let error = repo
        .create(&new_server("emby home"))
        .await
        .expect_err("duplicate");
    assert!(matches!(error, StorageError::Conflict(_)));

    // 非法地址与超时。
    let mut bad = new_server("bad url");
    bad.base_url = "http://user:pass@127.0.0.1:8096".to_owned();
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    let mut bad = new_server("bad timeout");
    bad.timeout_secs = 121;
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    let mut bad = new_server("bad query");
    bad.base_url = "http://127.0.0.1:8096/?x=1".to_owned();
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
}

#[tokio::test]
async fn media_server_patch_semantics_and_eviction_ready_update() {
    let (db, vault, _dir) = test_db("patch").await;
    let repo = MediaServerRepo::new(db.pool().clone(), vault.clone());
    let created = repo.create(&new_server("Emby")).await.expect("create");

    // 缺省 / 哨兵保留原密文。
    let kept = repo
        .update(created.id, &MediaServerPatch::default())
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(kept.api_key.as_deref(), Some("super-secret-api-key"));
    let kept = repo
        .update(
            created.id,
            &MediaServerPatch {
                api_key: Some(Some("[REDACTED]".to_owned())),
                name: Some("Emby Renamed".to_owned()),
                ..MediaServerPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(kept.name, "Emby Renamed");
    assert_eq!(kept.api_key.as_deref(), Some("super-secret-api-key"));

    // 设置新密钥。
    let rotated = repo
        .update(
            created.id,
            &MediaServerPatch {
                api_key: Some(Some("new-key".to_owned())),
                ..MediaServerPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(rotated.api_key.as_deref(), Some("new-key"));

    // null 显式清空。
    let cleared = repo
        .update(
            created.id,
            &MediaServerPatch {
                api_key: Some(None),
                ..MediaServerPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(cleared.api_key, None);
    let raw: Option<String> = sqlx::query_scalar("SELECT api_key FROM media_servers WHERE id = ?")
        .bind(created.id)
        .fetch_one(db.pool())
        .await
        .expect("raw");
    assert_eq!(raw, None);

    // 启用选项列表与分页。
    let (options, total) = repo.list_active_options_page(1, 10).await.expect("options");
    assert_eq!(total, 1);
    assert_eq!(options[0].id, created.id);
    assert_eq!(options[0].kind, MediaServerKind::Emby);
    assert!(repo.delete(created.id).await.expect("delete"));
    assert!(!repo.delete(created.id).await.expect("delete again"));
    assert!(repo.get_by_id(created.id).await.expect("get").is_none());
}

#[tokio::test]
async fn tampered_media_server_api_key_fails_closed() {
    let (db, vault, _dir) = test_db("tamper").await;
    let repo = MediaServerRepo::new(db.pool().clone(), vault.clone());
    let created = repo.create(&new_server("Emby")).await.expect("create");
    let raw: String = sqlx::query_scalar("SELECT api_key FROM media_servers WHERE id = ?")
        .bind(created.id)
        .fetch_one(db.pool())
        .await
        .expect("raw");
    let mut tampered = raw.into_bytes();
    let last = tampered.len() - 1;
    tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).expect("utf8");
    sqlx::query("UPDATE media_servers SET api_key = ? WHERE id = ?")
        .bind(&tampered)
        .bind(created.id)
        .execute(db.pool())
        .await
        .expect("tamper update");
    let error = repo
        .get_by_id(created.id)
        .await
        .expect_err("tamper must fail");
    assert!(matches!(error, StorageError::Encryption(_)));
    let migration_error = db
        .migrate_credentials(&vault)
        .await
        .expect_err("startup validation must fail closed");
    assert!(matches!(migration_error, StorageError::Encryption(_)));

    // 明文同样 fail-closed。
    sqlx::query("UPDATE media_servers SET api_key = 'plaintext-key' WHERE id = ?")
        .bind(created.id)
        .execute(db.pool())
        .await
        .expect("plaintext update");
    let error = repo
        .get_by_id(created.id)
        .await
        .expect_err("plaintext must fail");
    assert!(matches!(error, StorageError::Encryption(_)));
}

#[tokio::test]
async fn watch_directory_crud_validation_and_transfer_cascade() {
    let (db, vault, _dir) = test_db("watch").await;
    let repo = WatchDirectoryRepo::new(db.pool().clone());
    let created = repo
        .create(&NewWatchDirectory {
            name: "Movies".to_owned(),
            source_dir: "/tmp/omnipilot-src".to_owned(),
            target_dir: "/tmp/omnipilot-dst".to_owned(),
            transfer_mode: TransferMode::Hardlink,
            media_type: Some(MediaType::Movie),
            rename_template: Some("{title} ({year})/{title}{ext}".to_owned()),
            overwrite_mode: OverwriteMode::Skip,
            scrape_nfo: true,
            download_artwork: false,
            auto_refresh_media_servers: true,
            is_active: true,
        })
        .await
        .expect("create");
    assert_eq!(created.media_type, Some(MediaType::Movie));
    assert_eq!(created.transfer_mode, TransferMode::Hardlink);

    let mut bad = NewWatchDirectory {
        name: "Bad".to_owned(),
        source_dir: "relative/path".to_owned(),
        target_dir: "/tmp/dst".to_owned(),
        transfer_mode: TransferMode::Copy,
        media_type: None,
        rename_template: None,
        overwrite_mode: OverwriteMode::Skip,
        scrape_nfo: true,
        download_artwork: false,
        auto_refresh_media_servers: true,
        is_active: true,
    };
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.source_dir = "/tmp/src".to_owned();
    bad.rename_template = Some("../escape/{title}{ext}".to_owned());
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.rename_template = Some("{unknown}{ext}".to_owned());
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.rename_template = Some("{title}{ext}".to_owned());
    bad.media_type = Some(MediaType::Music);
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.media_type = None;
    bad.name = "movies".to_owned();
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::Conflict(_))
    ));

    let updated = repo
        .update(
            created.id,
            &WatchDirectoryPatch {
                rename_template: Some(None),
                media_type: Some(None),
                transfer_mode: Some(TransferMode::Move),
                is_active: Some(false),
                ..WatchDirectoryPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.rename_template, None);
    assert_eq!(updated.media_type, None);
    assert_eq!(updated.transfer_mode, TransferMode::Move);
    assert!(!updated.is_active);
    assert!(repo.list_active().await.expect("active").is_empty());

    let user = create_user(&db, &vault, "alice").await;
    let transfers = TransferRecordRepo::new(db.pool().clone());
    let record = transfers
        .create(&NewTransferRecord {
            user_id: Some(user.id),
            watch_directory_id: Some(created.id),
            source_path: "/tmp/omnipilot-src/a.mkv".to_owned(),
            target_path: "/tmp/omnipilot-dst/a.mkv".to_owned(),
            transfer_mode: TransferMode::Move,
            status: TransferStatus::Pending,
            media_type: Some(MediaType::Movie),
            media_source: Some("tmdb".to_owned()),
            media_id: Some("42".to_owned()),
            title: Some("A".to_owned()),
            year: Some(2024),
            season: None,
            episode: None,
            file_size: 100,
            nfo_written: false,
            artwork_written: false,
            error_message: None,
        })
        .await
        .expect("record");
    let completed = transfers
        .update(
            record.id,
            &TransferRecordPatch {
                status: Some(TransferStatus::Completed),
                nfo_written: Some(true),
                error_message: Some(Some("  note\n".to_owned())),
                ..TransferRecordPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(completed.status, TransferStatus::Completed);
    assert!(completed.nfo_written);
    assert_eq!(completed.error_message.as_deref(), Some("note"));
    let (listed, total) = transfers
        .list_page(Some(user.id), Some(TransferStatus::Completed), 1, 10)
        .await
        .expect("list");
    assert_eq!(total, 1);
    assert_eq!(listed[0].id, record.id);
    let (_, total) = transfers
        .list_page(Some(user.id), Some(TransferStatus::Failed), 1, 10)
        .await
        .expect("list");
    assert_eq!(total, 0);

    // 删除监控目录：记录保留，外键置空。
    assert!(repo.delete(created.id).await.expect("delete"));
    let after = transfers
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(after.watch_directory_id, None);

    // 删除用户：transfer.user_id 置空，订阅级联删除。
    let subs = SubscriptionRepo::new(db.pool().clone());
    let subscription = subs
        .create(&NewSubscription {
            user_id: user.id,
            title: "A".to_owned(),
            media_type: MediaType::Movie,
            media_source: "tmdb".to_owned(),
            media_id: "42".to_owned(),
            year: Some(2024),
            season: None,
            episode_offset: 0,
            total_episodes: None,
            downloaded_episodes: Vec::new(),
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 3600,
            next_check_at: None,
            priority_profile_id: None,
        })
        .await
        .expect("subscription");
    let users = UserRepo::new(db.pool().clone(), vault.clone());
    assert!(users.delete(user.id).await.expect("delete user"));
    let after = transfers
        .get_by_id(record.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(after.user_id, None);
    assert!(
        subs.get_by_id(subscription.id)
            .await
            .expect("get")
            .is_none()
    );
}

#[tokio::test]
async fn subscription_uniqueness_validation_and_owner_scoping() {
    let (db, vault, _dir) = test_db("subscriptions").await;
    let users = UserRepo::new(db.pool().clone(), vault.clone());
    let alice = create_user(&db, &vault, "alice").await;
    let bob = create_user(&db, &vault, "bob").await;
    let repo = SubscriptionRepo::new(db.pool().clone());

    let base = |user_id: i64, season: Option<i64>| NewSubscription {
        user_id,
        title: "Show".to_owned(),
        media_type: if season.is_some() {
            MediaType::Tv
        } else {
            MediaType::Movie
        },
        media_source: "tmdb".to_owned(),
        media_id: "100".to_owned(),
        year: Some(2020),
        season,
        episode_offset: 0,
        total_episodes: season.map(|_| 10),
        downloaded_episodes: vec![3, 1, 1, 2],
        quality_filter: Some("  BluRay, WEB-DL ".to_owned()),
        resolution_filter: None,
        site_ids: vec![2, 1, 2],
        downloader_id: None,
        save_path: None,
        status: SubscriptionStatus::Active,
        check_interval_secs: 3600,
        next_check_at: None,
        priority_profile_id: None,
    };

    let movie = repo
        .create(&base(alice.id, None))
        .await
        .expect("create movie");
    assert_eq!(movie.downloaded_episodes, vec![1, 2, 3]);
    assert_eq!(movie.site_ids, vec![1, 2]);
    assert_eq!(movie.quality_filter.as_deref(), Some("BluRay, WEB-DL"));

    // 活跃重复冲突。
    let error = repo
        .create(&base(alice.id, None))
        .await
        .expect_err("duplicate");
    assert!(matches!(error, StorageError::Conflict(_)));
    // 其他用户允许。
    repo.create(&base(bob.id, None)).await.expect("bob movie");
    // 不同季号允许。
    let tv = repo.create(&base(alice.id, Some(1))).await.expect("tv s1");
    repo.create(&base(alice.id, Some(2))).await.expect("tv s2");
    let error = repo
        .create(&base(alice.id, Some(1)))
        .await
        .expect_err("dup season");
    assert!(matches!(error, StorageError::Conflict(_)));

    // 完成后允许重新订阅同一媒体。
    let completed = repo
        .update(
            movie.id,
            Some(alice.id),
            &SubscriptionPatch {
                status: Some(SubscriptionStatus::Completed),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("complete")
        .expect("exists");
    assert_eq!(completed.status, SubscriptionStatus::Completed);
    repo.create(&base(alice.id, None))
        .await
        .expect("recreate after completed");

    // 其他用户不能更新/删除 alice 的订阅（WHERE id AND user_id 原子隔离）。
    let denied = repo
        .update(
            tv.id,
            Some(bob.id),
            &SubscriptionPatch {
                title: Some("hijack".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("update");
    assert!(denied.is_none());
    assert!(!repo.delete(tv.id, Some(bob.id)).await.expect("delete"));
    let still = repo.get_by_id(tv.id).await.expect("get").expect("exists");
    assert_eq!(still.title, "Show");
    // 超管（owner=None）可操作。
    assert!(repo.delete(tv.id, None).await.expect("admin delete"));

    // 更新为与既有活跃项冲突。
    let active = repo.create(&base(alice.id, Some(3))).await.expect("tv s3");
    let error = repo
        .update(
            active.id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                episode_offset: None,
                total_episodes: Some(Some(10)),
                downloaded_episodes: Some(vec![1, 2, 3]),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("conflict");
    assert!(matches!(error, StorageError::Conflict(_)));

    // 校验边界。
    let mut bad = base(alice.id, Some(4));
    bad.check_interval_secs = 299;
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.check_interval_secs = 604_801;
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.check_interval_secs = 604_800;
    bad.downloaded_episodes = vec![0];
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.downloaded_episodes = Vec::new();
    bad.season = Some(4);
    bad.media_type = MediaType::Movie;
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));
    bad.media_type = MediaType::Tv;
    bad.media_source = "imdb".to_owned();
    assert!(matches!(
        repo.create(&bad).await,
        Err(StorageError::InvalidData(_))
    ));

    // 删除用户级联删除其订阅。
    assert!(users.delete(alice.id).await.expect("delete alice"));
    let (_, total) = repo
        .list_page(Some(alice.id), None, None, 1, 50)
        .await
        .expect("list");
    assert_eq!(total, 0);
}

#[tokio::test]
async fn tv_subscription_requires_season() {
    let (db, vault, _dir) = test_db("season-required").await;
    let alice = create_user(&db, &vault, "alice").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let mut input = NewSubscription {
        user_id: alice.id,
        title: "Show".to_owned(),
        media_type: MediaType::Tv,
        media_source: "tmdb".to_owned(),
        media_id: "season-required".to_owned(),
        year: Some(2024),
        season: None,
        episode_offset: 0,
        total_episodes: Some(10),
        downloaded_episodes: Vec::new(),
        quality_filter: None,
        resolution_filter: None,
        site_ids: Vec::new(),
        downloader_id: None,
        save_path: None,
        status: SubscriptionStatus::Active,
        check_interval_secs: 3600,
        next_check_at: None,
        priority_profile_id: None,
    };
    let error = repo.create(&input).await.expect_err("tv without season");
    match error {
        StorageError::InvalidData(message) => {
            assert!(
                message.starts_with("season: "),
                "message must start with season prefix: {message}"
            );
            assert!(
                message.contains("必须指定季号"),
                "message must explain season is required: {message}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    input.season = Some(0);
    repo.create(&input).await.expect("season zero is valid");
    input.media_id = "season-too-large".to_owned();
    input.season = Some(10_001);
    let error = repo.create(&input).await.expect_err("season range");
    assert!(matches!(error, StorageError::InvalidData(_)));

    input.media_type = MediaType::Movie;
    input.media_id = "movie-with-season".to_owned();
    input.season = Some(1);
    let error = repo.create(&input).await.expect_err("movie season");
    assert!(matches!(error, StorageError::InvalidData(_)));
}

#[tokio::test]
async fn legacy_tv_without_season_can_be_renamed_and_paused_but_not_resumed() {
    let (db, vault, _dir) = test_db("completed-legacy-season").await;
    let alice = create_user(&db, &vault, "alice").await;
    for (media_id, status) in [
        ("legacy-completed", "completed"),
        ("legacy-paused", "paused"),
    ] {
        sqlx::query(
            "INSERT INTO subscriptions \
             (user_id, title, media_type, media_source, media_id, season, status, \
              check_interval_secs, next_check_at, created_at, updated_at) \
             VALUES (?, 'Legacy Show', 'tv', 'tmdb', ?, NULL, ?, 3600, 1, 1, 1)",
        )
        .bind(alice.id)
        .bind(media_id)
        .bind(status)
        .execute(db.pool())
        .await
        .expect("legacy subscription");
    }
    let repo = SubscriptionRepo::new(db.pool().clone());
    let completed_id: i64 =
        sqlx::query_scalar("SELECT id FROM subscriptions WHERE media_id = 'legacy-completed'")
            .fetch_one(db.pool())
            .await
            .expect("completed id");
    let updated = repo
        .update(
            completed_id,
            Some(alice.id),
            &SubscriptionPatch {
                title: Some("Renamed Show".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("completed legacy patch")
        .expect("completed exists");
    assert_eq!(updated.title, "Renamed Show");
    assert_eq!(updated.season, None);
    assert_eq!(updated.status, SubscriptionStatus::Completed);

    let change_season = repo
        .update(
            completed_id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("completed cannot change season");
    assert!(matches!(change_season, StorageError::Conflict(_)));

    let paused_id: i64 =
        sqlx::query_scalar("SELECT id FROM subscriptions WHERE media_id = 'legacy-paused'")
            .fetch_one(db.pool())
            .await
            .expect("paused id");
    let renamed = repo
        .update(
            paused_id,
            Some(alice.id),
            &SubscriptionPatch {
                title: Some("Renamed Show".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("paused legacy rename")
        .expect("paused exists");
    assert_eq!(renamed.title, "Renamed Show");
    assert_eq!(renamed.season, None);
    assert_eq!(renamed.status, SubscriptionStatus::Paused);
    repo.pause(paused_id, Some(alice.id))
        .await
        .expect("paused legacy pause again");

    let error = repo
        .update(
            paused_id,
            Some(alice.id),
            &SubscriptionPatch {
                status: Some(SubscriptionStatus::Active),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("becoming active still requires season");
    match error {
        StorageError::InvalidData(message) => {
            assert!(message.starts_with("season: "), "{message}");
            assert!(message.contains("必须指定季号"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let set_error = || async {
        sqlx::query(
            "UPDATE subscriptions SET last_error = \
             '请填写季号（并确认已下载集数和总集数）后恢复订阅' WHERE id = ?",
        )
        .bind(paused_id)
        .execute(db.pool())
        .await
        .expect("seed last_error");
    };
    set_error().await;
    let activated = repo
        .update(
            paused_id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(1)),
                status: Some(SubscriptionStatus::Active),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("fill season and activate")
        .expect("paused exists");
    assert_eq!(activated.status, SubscriptionStatus::Active);
    assert_eq!(activated.season, Some(1));
    assert_eq!(
        activated.last_error, None,
        "activation must clear last_error"
    );

    repo.pause(paused_id, Some(alice.id))
        .await
        .expect("pause before resume");
    set_error().await;
    let resumed = repo
        .resume(paused_id, Some(alice.id))
        .await
        .expect("resume")
        .expect("paused exists");
    assert_eq!(resumed.status, SubscriptionStatus::Active);
    assert_eq!(resumed.last_error, None, "resume must clear last_error");

    let kept_season = repo
        .update(
            paused_id,
            Some(alice.id),
            &SubscriptionPatch {
                media_type: Some(MediaType::Movie),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("a movie cannot keep the season");
    assert!(
        kept_season.to_string().contains("电影订阅不能指定季号"),
        "{kept_season}"
    );
}

#[tokio::test]
async fn subscription_patch_identity_requires_total_and_immediate_recheck() {
    let (db, vault, _dir) = test_db("subscription-patch-guards").await;
    let alice = create_user(&db, &vault, "alice").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let new = |media_id: &str, season: i64, total: Option<i64>, downloaded: Vec<u32>, status| {
        NewSubscription {
            user_id: alice.id,
            title: "Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: media_id.to_owned(),
            year: Some(2020),
            season: Some(season),
            episode_offset: 0,
            total_episodes: total,
            downloaded_episodes: downloaded,
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status,
            check_interval_secs: 3600,
            next_check_at: Some(4_000_000_000),
            priority_profile_id: None,
        }
    };

    // 两个字段都缺时一次说全，且记录保持原样。
    let both = repo
        .create(&new("100", 1, Some(1), vec![1], SubscriptionStatus::Active))
        .await
        .expect("create both");
    let original = repo.get_by_id(both.id).await.expect("get").expect("exists");
    let error = repo
        .update(
            both.id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("missing both");
    assert!(
        matches!(
            &error,
            StorageError::InvalidData(message)
                if message.starts_with("downloaded_episodes: ")
                    && message.contains("请同时提交已下载集数")
                    && message.contains("请同时提交总集数")
                    && !message.contains("total_episodes:")
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        repo.get_by_id(both.id).await.expect("get").expect("exists"),
        original
    );

    // total_episodes 传 null 可通过，并立刻进入检查。
    let before = omni_storage::unix_now();
    let patched = repo
        .update(
            both.id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                downloaded_episodes: Some(Vec::new()),
                total_episodes: Some(None),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("null total")
        .expect("exists");
    let after = omni_storage::unix_now();
    assert_eq!(patched.season, Some(2));
    assert_eq!(patched.total_episodes, None);
    assert!(patched.downloaded_episodes.is_empty());
    assert!(
        patched.next_check_at >= before && patched.next_check_at <= after,
        "identity change must schedule an immediate check: {} not in {before}..={after}",
        patched.next_check_at
    );

    // 只缺总集数也拒绝；只改偏移不要求总集数，且总集数保持不变。
    let only_total = repo
        .create(&new(
            "101",
            1,
            Some(12),
            Vec::new(),
            SubscriptionStatus::Active,
        ))
        .await
        .expect("create only total");
    let original = repo
        .get_by_id(only_total.id)
        .await
        .expect("get")
        .expect("exists");
    let error = repo
        .update(
            only_total.id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("missing total");
    assert!(
        matches!(&error, StorageError::InvalidData(message) if message.contains("total_episodes")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        repo.get_by_id(only_total.id)
            .await
            .expect("get")
            .expect("exists"),
        original
    );
    let shifted = repo
        .update(
            only_total.id,
            Some(alice.id),
            &SubscriptionPatch {
                episode_offset: Some(3),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("offset only")
        .expect("exists");
    assert_eq!(shifted.episode_offset, 3);
    assert_eq!(shifted.total_episodes, Some(12));

    // 已完结订阅修改季被拒绝，提示新建订阅。
    let completed = repo
        .create(&new(
            "102",
            1,
            Some(1),
            vec![1],
            SubscriptionStatus::Completed,
        ))
        .await
        .expect("create completed");
    let original = repo
        .get_by_id(completed.id)
        .await
        .expect("get")
        .expect("exists");
    let error = repo
        .update(
            completed.id,
            Some(alice.id),
            &SubscriptionPatch {
                season: Some(Some(2)),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect_err("completed season change");
    assert!(
        matches!(&error, StorageError::Conflict(message) if message.contains("new subscription")),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        repo.get_by_id(completed.id)
            .await
            .expect("get")
            .expect("exists"),
        original
    );

    // 电影新建带非零偏移拒绝；0 偏移可正常保存。
    let mut movie_input = new(
        "movie-check",
        1,
        None,
        Vec::new(),
        SubscriptionStatus::Active,
    );
    movie_input.media_type = MediaType::Movie;
    movie_input.season = None;
    for offset_value in [4, -4] {
        movie_input.episode_offset = offset_value;
        let movie_error = repo
            .create(&movie_input)
            .await
            .expect_err("movie with non-zero episode offset must fail creation");
        assert!(matches!(
            movie_error,
            StorageError::InvalidData(ref message) if message.starts_with("episode_offset: ")
        ));
    }
    movie_input.episode_offset = 0;
    movie_input.total_episodes = Some(5);
    let zero_movie = repo
        .create(&movie_input)
        .await
        .expect("movie with zero offset and total five");

    // 剧集改电影时：不带偏移清零失败；带 0 后成功。
    let mut shifted_tv = new(
        "switching-to-movie",
        2,
        None,
        Vec::new(),
        SubscriptionStatus::Active,
    );
    shifted_tv.episode_offset = 4;
    let shifted_tv = repo
        .create(&shifted_tv)
        .await
        .expect("create shifted TV subscription");
    let forget_offset_patch = SubscriptionPatch {
        media_type: Some(MediaType::Movie),
        season: Some(None),
        ..SubscriptionPatch::default()
    };
    let unset_clear_error = repo
        .update(shifted_tv.id, Some(alice.id), &forget_offset_patch)
        .await
        .expect_err("TV to Movie without clearing offset must be rejected");
    assert!(matches!(
        unset_clear_error,
        StorageError::InvalidData(ref message) if message.starts_with("episode_offset: ")
    ));
    let mut clear_offset_patch = forget_offset_patch.clone();
    clear_offset_patch.episode_offset = Some(0);
    let movie_result = repo
        .update(shifted_tv.id, Some(alice.id), &clear_offset_patch)
        .await
        .expect("clearing offset on TV to Movie succeeds")
        .expect("converted subscription exists");
    assert_eq!(movie_result.media_type, MediaType::Movie);
    assert_eq!(movie_result.episode_offset, 0);

    // 电影改回剧集后又能设置偏移。
    let back_to_tv = repo
        .update(
            movie_result.id,
            Some(alice.id),
            &SubscriptionPatch {
                media_type: Some(MediaType::Tv),
                season: Some(Some(3)),
                episode_offset: Some(-4),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("Movie back to TV with episode offset")
        .expect("back-converted subscription exists");
    assert_eq!(back_to_tv.media_type, MediaType::Tv);
    assert_eq!(zero_movie.episode_offset, 0);
    assert_eq!(back_to_tv.season, Some(3));
    assert_eq!(back_to_tv.episode_offset, -4);
}

#[tokio::test]
async fn subscription_due_query_and_check_state_round_trip() {
    let (db, vault, _dir) = test_db("due").await;
    let user = create_user(&db, &vault, "carol").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let make = |media_id: &str, status: SubscriptionStatus, next: i64| NewSubscription {
        user_id: user.id,
        title: format!("Title {media_id}"),
        media_type: MediaType::Movie,
        media_source: "douban".to_owned(),
        media_id: media_id.to_owned(),
        year: None,
        season: None,
        episode_offset: 0,
        total_episodes: None,
        downloaded_episodes: Vec::new(),
        quality_filter: None,
        resolution_filter: None,
        site_ids: Vec::new(),
        downloader_id: None,
        save_path: None,
        status,
        check_interval_secs: 300,
        next_check_at: Some(next),
        priority_profile_id: None,
    };
    let due_a = repo
        .create(&make("a", SubscriptionStatus::Active, 100))
        .await
        .expect("a");
    let _due_b = repo
        .create(&make("b", SubscriptionStatus::Active, 50))
        .await
        .expect("b");
    let _future = repo
        .create(&make("c", SubscriptionStatus::Active, 500))
        .await
        .expect("c");
    let _paused = repo
        .create(&make("d", SubscriptionStatus::Paused, 10))
        .await
        .expect("d");
    let _completed = repo
        .create(&make("e", SubscriptionStatus::Completed, 10))
        .await
        .expect("e");

    let due = repo.list_due(200, 16).await.expect("due");
    let ids: Vec<String> = due.iter().map(|item| item.media_id.clone()).collect();
    assert_eq!(ids, vec!["b".to_owned(), "a".to_owned()]);
    let limited = repo.list_due(200, 1).await.expect("limited");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].media_id, "b");

    let updated = repo
        .update_check_state(
            due_a.id,
            user.id,
            due_a.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &[5, 2, 5],
                status: SubscriptionStatus::Active,
                last_checked_at: 1_000,
                next_check_at: 4_600,
                last_error: Some("  some error\n"),
            },
        )
        .await
        .expect("update state")
        .expect("exists");
    assert_eq!(updated.downloaded_episodes, vec![2, 5]);
    assert_eq!(updated.status, SubscriptionStatus::Active);
    assert_eq!(updated.last_checked_at, Some(1_000));
    assert_eq!(updated.next_check_at, 4_600);
    assert_eq!(updated.last_error.as_deref(), Some("some error"));
    // 旧 updated_at 的 CAS 必须失败（不覆盖新状态）。
    let stale = repo
        .update_check_state(
            due_a.id,
            user.id,
            due_a.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &[9],
                status: SubscriptionStatus::Completed,
                last_checked_at: 1_100,
                next_check_at: 4_700,
                last_error: None,
            },
        )
        .await
        .expect("stale update");
    assert!(stale.is_none());
    let cleared = repo
        .update_check_state(
            due_a.id,
            user.id,
            updated.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &[2, 5],
                status: SubscriptionStatus::Completed,
                last_checked_at: 1_000,
                next_check_at: 4_600,
                last_error: None,
            },
        )
        .await
        .expect("clear error")
        .expect("exists");
    assert_eq!(cleared.last_error, None);
    assert_eq!(cleared.status, SubscriptionStatus::Completed);
    // 已完成的订阅不再被 CAS 覆盖。
    let after_complete = repo
        .update_check_state(
            due_a.id,
            user.id,
            cleared.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &[2, 5, 6],
                status: SubscriptionStatus::Active,
                last_checked_at: 1_200,
                next_check_at: 4_800,
                last_error: None,
            },
        )
        .await
        .expect("completed update");
    assert!(after_complete.is_none());

    // 级联：删除用户后列表为空。
    let users = UserRepo::new(db.pool().clone(), vault.clone());
    assert!(users.delete(user.id).await.expect("delete"));
    let (items, total) = repo.list_page(None, None, None, 1, 50).await.expect("list");
    assert!(items.is_empty());
    assert_eq!(total, 0);
}

#[tokio::test]
async fn subscription_same_second_cas_is_monotonic_and_completed_is_terminal() {
    let (db, vault, _dir) = test_db("subscription-cas-terminal").await;
    let user = create_user(&db, &vault, "dora").await;
    let repo = SubscriptionRepo::new(db.pool().clone());
    let make = |media_id: &str, status: SubscriptionStatus| NewSubscription {
        user_id: user.id,
        title: format!("Title {media_id}"),
        media_type: MediaType::Movie,
        media_source: "douban".to_owned(),
        media_id: media_id.to_owned(),
        year: None,
        season: None,
        episode_offset: 0,
        total_episodes: None,
        downloaded_episodes: Vec::new(),
        quality_filter: None,
        resolution_filter: None,
        site_ids: Vec::new(),
        downloader_id: None,
        save_path: None,
        status,
        check_interval_secs: 300,
        next_check_at: Some(100),
        priority_profile_id: None,
    };
    let created = repo
        .create(&make("same-second", SubscriptionStatus::Active))
        .await
        .expect("create active");
    let patched = repo
        .update(
            created.id,
            Some(user.id),
            &SubscriptionPatch {
                title: Some("Patched".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("patch")
        .expect("exists");
    assert!(
        patched.updated_at > created.updated_at,
        "updated_at must strictly increase even within the same Unix second"
    );
    // 旧 expected_updated_at 的 CAS 必须失败且不能覆盖同秒 PATCH。
    let stale = repo
        .update_check_state(
            created.id,
            user.id,
            created.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &[1],
                status: SubscriptionStatus::Completed,
                last_checked_at: 1_000,
                next_check_at: 1_300,
                last_error: None,
            },
        )
        .await
        .expect("stale cas");
    assert!(stale.is_none());
    let unchanged = repo
        .get_by_id(created.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.title, "Patched");
    assert_eq!(unchanged.status, SubscriptionStatus::Active);
    assert!(unchanged.downloaded_episodes.is_empty());
    // 第二次 PATCH 仍严格递增。
    let patched_again = repo
        .update(
            created.id,
            Some(user.id),
            &SubscriptionPatch {
                title: Some("Patched Again".to_owned()),
                ..SubscriptionPatch::default()
            },
        )
        .await
        .expect("patch again")
        .expect("exists");
    assert!(patched_again.updated_at > patched.updated_at);
    let cas_after_patch = repo
        .update_check_state(
            created.id,
            user.id,
            patched_again.updated_at,
            &omni_storage::CheckStateUpdate {
                downloaded_episodes: &[2],
                status: SubscriptionStatus::Active,
                last_checked_at: 1_100,
                next_check_at: 1_400,
                last_error: None,
            },
        )
        .await
        .expect("cas after patch")
        .expect("exists");
    assert!(cas_after_patch.updated_at > patched_again.updated_at);

    // Completed 是绝对不可逆终态：pause / PATCH→Paused / PATCH→Active / resume 全部 Conflict。
    let completed = repo
        .create(&make("terminal", SubscriptionStatus::Completed))
        .await
        .expect("create completed");
    for result in [
        repo.pause(completed.id, Some(user.id)).await,
        repo.update(
            completed.id,
            Some(user.id),
            &SubscriptionPatch {
                status: Some(SubscriptionStatus::Paused),
                ..SubscriptionPatch::default()
            },
        )
        .await,
        repo.update(
            completed.id,
            Some(user.id),
            &SubscriptionPatch {
                status: Some(SubscriptionStatus::Active),
                ..SubscriptionPatch::default()
            },
        )
        .await,
        repo.resume(completed.id, Some(user.id)).await,
    ] {
        assert!(
            matches!(result, Err(StorageError::Conflict(_))),
            "completed subscription transition must conflict: {result:?}"
        );
    }
    let still_completed = repo
        .get_by_id(completed.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(still_completed.status, SubscriptionStatus::Completed);
    assert_eq!(still_completed.updated_at, completed.updated_at);
}

#[tokio::test]
async fn watch_overlap_active_source_conflict_and_template_extension_validation() {
    let (db, _vault, _dir) = test_db("watch-overlap").await;
    let repo = WatchDirectoryRepo::new(db.pool().clone());
    let root = TempDir::new("watch-overlap-root");
    let source = root.path.join("s");
    let nested = source.join("in");
    let source_out = source.join("out");
    let target = root.path.join("target");
    let target_two = root.path.join("target-two");
    std::fs::create_dir_all(&nested).expect("nested");
    std::fs::create_dir_all(&target).expect("target");
    std::fs::create_dir_all(&target_two).expect("target two");

    let make = |name: &str,
                source_dir: &std::path::Path,
                target_dir: &std::path::Path,
                template: Option<&str>,
                is_active: bool| NewWatchDirectory {
        name: name.to_owned(),
        source_dir: source_dir.to_string_lossy().into_owned(),
        target_dir: target_dir.to_string_lossy().into_owned(),
        transfer_mode: TransferMode::Copy,
        media_type: None,
        rename_template: template.map(str::to_owned),
        overwrite_mode: OverwriteMode::Skip,
        scrape_nfo: false,
        download_artwork: false,
        auto_refresh_media_servers: false,
        is_active,
    };

    // source=/s, target=/s/out 与 source=/s/in, target=/s 均必须拒绝。
    assert!(matches!(
        repo.create(&make("child-target", &source, &source_out, None, true))
            .await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(matches!(
        repo.create(&make("parent-target", &nested, &source, None, true))
            .await,
        Err(StorageError::InvalidData(_))
    ));
    // 模板最终扩展名必须属于媒体白名单：{title}.nfo / poster.jpg / 无扩展名均拒绝。
    for bad_template in [
        "{title}.nfo",
        "{title}/poster.jpg",
        "{title}",
        "{title}.{season}",
    ] {
        assert!(
            omni_storage::validate_rename_template(Some(bad_template)).is_err(),
            "template should be rejected: {bad_template}"
        );
    }
    assert!(omni_storage::validate_rename_template(Some("{title} ({year})/{title}{ext}")).is_ok());
    assert!(omni_storage::validate_rename_template(Some("{title}.mkv")).is_ok());
    assert!(matches!(
        repo.create(&make(
            "nfo-target",
            &nested,
            &target,
            Some("{title}.nfo"),
            true
        ))
        .await,
        Err(StorageError::InvalidData(_))
    ));

    let first = repo
        .create(&make("first", &nested, &target, Some("{title}{ext}"), true))
        .await
        .expect("first watch creates");
    // 两条活跃规则共用同一（或重叠）source_dir：Conflict。
    assert!(matches!(
        repo.create(&make("second-active", &nested, &target_two, None, true))
            .await,
        Err(StorageError::Conflict(_))
    ));
    let second = repo
        .create(&make("second-inactive", &nested, &target_two, None, false))
        .await
        .expect("inactive duplicate source allowed");
    // 启用第二条（第一条仍活跃）必须冲突。
    assert!(matches!(
        repo.update(
            second.id,
            &WatchDirectoryPatch {
                is_active: Some(true),
                ..WatchDirectoryPatch::default()
            },
        )
        .await,
        Err(StorageError::Conflict(_))
    ));
    // 停用第一条后可启用第二条。
    repo.update(
        first.id,
        &WatchDirectoryPatch {
            is_active: Some(false),
            ..WatchDirectoryPatch::default()
        },
    )
    .await
    .expect("first deactivates");
    let enabled = repo
        .update(
            second.id,
            &WatchDirectoryPatch {
                is_active: Some(true),
                ..WatchDirectoryPatch::default()
            },
        )
        .await
        .expect("second enables")
        .expect("exists");
    assert!(enabled.is_active);

    // 跨规则 target <-> source 双向重叠：链式 A(/chain-s -> /chain-t) 与
    // B(/chain-t -> /chain-u)、反向回环 C(/chain-u -> /chain-s) 均必须 Conflict。
    let chain_s = root.path.join("chain-s");
    let chain_t = root.path.join("chain-t");
    let chain_u = root.path.join("chain-u");
    std::fs::create_dir_all(&chain_s).expect("chain s");
    std::fs::create_dir_all(&chain_t).expect("chain t");
    std::fs::create_dir_all(&chain_u).expect("chain u");
    repo.create(&make("chain-a", &chain_s, &chain_t, None, true))
        .await
        .expect("chain a creates");
    for (name, from, to) in [
        ("chain-b", &chain_t, &chain_u),
        ("chain-c", &chain_u, &chain_s),
        ("chain-reverse", &chain_t, &chain_s),
    ] {
        assert!(
            matches!(
                repo.create(&make(name, from, to, None, true)).await,
                Err(StorageError::Conflict(_))
            ),
            "{name} must be rejected for cross-rule target/source overlap"
        );
    }
}

#[tokio::test]
async fn list_due_skips_inactive_owners_and_episode_limits_follow_max_episode_number() {
    let (db, vault, _dir) = test_db("due-owner").await;
    let users = UserRepo::new(db.pool().clone(), vault.clone());
    let repo = SubscriptionRepo::new(db.pool().clone());
    let mut inactive_ids = Vec::new();
    for index in 0..16 {
        let user = users
            .create(&NewUser {
                name: format!("inactive-{index}"),
                email: None,
                hashed_password: None,
                is_active: false,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("inactive user");
        inactive_ids.push(user.id);
        repo.create(&NewSubscription {
            user_id: user.id,
            title: "Inactive Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: format!("inactive-{index}"),
            year: Some(2024),
            season: Some(1),
            episode_offset: 0,
            total_episodes: Some(1),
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
        })
        .await
        .expect("inactive subscription");
    }
    let active_user = create_user(&db, &vault, "active-owner").await;
    let active = repo
        .create(&NewSubscription {
            user_id: active_user.id,
            title: "Active Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: "active".to_owned(),
            year: Some(2024),
            season: Some(1),
            episode_offset: 0,
            total_episodes: Some(1),
            downloaded_episodes: Vec::new(),
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 300,
            next_check_at: Some(100),
            priority_profile_id: None,
        })
        .await
        .expect("active subscription");
    let due = repo.list_due(200, 16).await.expect("due");
    assert_eq!(due.len(), 1, "inactive owners must not fill the due batch");
    assert_eq!(due[0].id, active.id);
    assert!(inactive_ids.len() == 16);

    let long = repo
        .create(&NewSubscription {
            user_id: active_user.id,
            title: "Long Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: "long-show".to_owned(),
            year: Some(2024),
            season: Some(1),
            episode_offset: 0,
            total_episodes: Some(1_001),
            downloaded_episodes: (1..=1_001).collect(),
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 300,
            next_check_at: None,
            priority_profile_id: None,
        })
        .await
        .expect("1001 episodes accepted");
    assert_eq!(long.downloaded_episodes.len(), 1_001);

    let max = repo
        .create(&NewSubscription {
            user_id: active_user.id,
            title: "Max Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: "max-show".to_owned(),
            year: Some(2024),
            season: Some(1),
            episode_offset: 0,
            total_episodes: Some(10_000),
            downloaded_episodes: (1..=10_000).collect(),
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 300,
            next_check_at: None,
            priority_profile_id: None,
        })
        .await
        .expect("10000 episodes accepted");
    assert_eq!(max.downloaded_episodes.len(), 10_000);

    assert!(matches!(
        repo.create(&NewSubscription {
            user_id: active_user.id,
            title: "Too Long Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: "too-long".to_owned(),
            year: Some(2024),
            season: Some(1),
            episode_offset: 0,
            total_episodes: Some(10_001),
            downloaded_episodes: Vec::new(),
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 300,
            next_check_at: None,
            priority_profile_id: None,
        })
        .await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(matches!(
        repo.create(&NewSubscription {
            user_id: active_user.id,
            title: "Bad Episode Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: "bad-episode".to_owned(),
            year: Some(2024),
            season: Some(1),
            episode_offset: 0,
            total_episodes: None,
            downloaded_episodes: vec![0],
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 300,
            next_check_at: None,
            priority_profile_id: None,
        })
        .await,
        Err(StorageError::InvalidData(_))
    ));
}
