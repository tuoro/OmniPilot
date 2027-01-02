//! 下载器与下载任务存储层集成测试：schema、AAD 加密、补丁语义与凭据迁移。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use omni_core::MediaType;
use omni_storage::vault::CIPHERTEXT_PREFIX;
use omni_storage::{
    CredentialVault, Database, DownloadStatus, DownloadTaskPatch, DownloadTaskRepo, DownloaderKind,
    DownloaderPatch, DownloaderPathMapping, DownloaderRepo, NewDownloadTask, NewDownloader,
    StorageError, validate_downloader_base_url,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn temp_dir(label: &str) -> TempDir {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "omnipilot-storage-it-{}-{label}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("test temp dir is created");
    TempDir { path }
}

async fn test_database(label: &str) -> (Database, TempDir, PathBuf) {
    let dir = temp_dir(label);
    let db_path = dir.path().join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
        .await
        .expect("test database initializes");
    (database, dir, db_path)
}

fn test_vault(seed: u8) -> CredentialVault {
    CredentialVault::from_master_key(&[seed; 32]).expect("vault builds")
}

fn new_downloader(name: &str) -> NewDownloader {
    NewDownloader {
        name: name.to_owned(),
        kind: DownloaderKind::Qbittorrent,
        base_url: "http://localhost:8080".to_owned(),
        username: Some("admin".to_owned()),
        password: Some("downloader-password-secret".to_owned()),
        default_save_path: Some("/downloads".to_owned()),
        default_category: Some("movies".to_owned()),
        default_tags: vec!["4k".to_owned(), "hdr".to_owned()],
        path_mappings: Vec::new(),
        is_default: false,
        is_active: true,
        timeout_secs: 15,
    }
}

fn info_hash(seed: char) -> String {
    seed.to_string().repeat(40)
}

fn new_task(downloader_id: i64, user_id: i64, hash: &str) -> NewDownloadTask {
    NewDownloadTask {
        downloader_id,
        user_id,
        info_hash: hash.to_owned(),
        alternate_hash: None,
        title: "Example.Release.2024.1080p".to_owned(),
        site_id: None,
        site_name: Some("Site".to_owned()),
        media_type: MediaType::Movie,
        media_source: Some("tmdb".to_owned()),
        media_id: Some("12345".to_owned()),
        season: None,
        episodes: None,
        save_path: Some("/downloads".to_owned()),
        category: Some("movies".to_owned()),
        tags: vec!["4k".to_owned(), "hdr".to_owned()],
        size_bytes: 1024,
        status: DownloadStatus::Queued,
    }
}

async fn insert_user(database: &Database, name: &str) -> i64 {
    let result = sqlx::query("INSERT INTO users (name) VALUES (?)")
        .bind(name)
        .execute(database.pool())
        .await
        .expect("user insert");
    result.last_insert_rowid()
}

async fn insert_site(database: &Database, domain: &str) -> i64 {
    let result =
        sqlx::query("INSERT INTO sites (name, domain, url, updated_at) VALUES (?, ?, ?, 1)")
            .bind(domain)
            .bind(domain)
            .bind(format!("https://{domain}"))
            .execute(database.pool())
            .await
            .expect("site insert");
    result.last_insert_rowid()
}

fn read_sidecars(db_path: &Path) -> Vec<u8> {
    let mut bytes = fs::read(db_path).expect("database file readable");
    for suffix in ["-wal", "-shm"] {
        let mut path = db_path.as_os_str().to_os_string();
        path.push(suffix);
        let candidate = PathBuf::from(path);
        if candidate.exists() {
            bytes.extend(fs::read(candidate).expect("sidecar readable"));
        }
    }
    bytes
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[tokio::test]
async fn migration_0005_creates_downloader_schema_and_records_version() {
    let (database, _dir, _db_path) = test_database("migration-0005").await;

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND name IN ('downloaders', 'download_tasks') ORDER BY name",
    )
    .fetch_all(database.pool())
    .await
    .expect("downloader tables");
    assert_eq!(tables, ["download_tasks", "downloaders"]);

    let downloader_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('downloaders') ORDER BY cid")
            .fetch_all(database.pool())
            .await
            .expect("downloader columns");
    assert_eq!(
        downloader_columns,
        [
            "id",
            "name",
            "kind",
            "base_url",
            "username",
            "password",
            "default_save_path",
            "default_category",
            "default_tags",
            "is_default",
            "is_active",
            "timeout_secs",
            "created_at",
            "updated_at",
            "path_mappings_json"
        ]
    );

    let task_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('download_tasks') ORDER BY cid")
            .fetch_all(database.pool())
            .await
            .expect("task columns");
    assert_eq!(
        task_columns,
        [
            "id",
            "downloader_id",
            "user_id",
            "info_hash",
            "alternate_hash",
            "title",
            "site_id",
            "site_name",
            "media_type",
            "media_source",
            "media_id",
            "season",
            "episodes",
            "save_path",
            "category",
            "tags",
            "size_bytes",
            "status",
            "created_at",
            "updated_at"
        ]
    );

    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' \
         AND tbl_name IN ('downloaders', 'download_tasks') \
         AND name NOT LIKE 'sqlite_autoindex%' ORDER BY name",
    )
    .fetch_all(database.pool())
    .await
    .expect("downloader indexes");
    assert_eq!(
        indexes,
        [
            "idx_download_tasks_alternate_hash",
            "ix_download_tasks_user_created",
            "ux_download_tasks_downloader_hash",
            "ux_downloaders_default",
            "ux_downloaders_name_nocase",
        ]
    );
    let alternate_index_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master \
         WHERE type = 'index' AND name = 'idx_download_tasks_alternate_hash'",
    )
    .fetch_one(database.pool())
    .await
    .expect("alternate hash index sql");
    assert!(
        alternate_index_sql.contains("WHERE alternate_hash IS NOT NULL"),
        "alternate hash index must be partial: {alternate_index_sql}"
    );

    let default_index_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'ux_downloaders_default'",
    )
    .fetch_one(database.pool())
    .await
    .expect("default index sql");
    assert!(default_index_sql.contains("WHERE is_default = 1"));

    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(database.pool())
            .await
            .expect("migration versions");
    assert_eq!(
        versions,
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
    );
    let applied_0005: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 5")
            .fetch_one(database.pool())
            .await
            .expect("0005 applied");
    assert_eq!(applied_0005, 1);

    // DB-level guards: case-insensitive unique name, single default, kind CHECK.
    sqlx::query(
        "INSERT INTO downloaders (name, kind, base_url, is_default, created_at, updated_at) \
         VALUES ('Alpha', 'qbittorrent', 'http://localhost:8080', 1, 1, 1)",
    )
    .execute(database.pool())
    .await
    .expect("first downloader");
    let duplicate_case = sqlx::query(
        "INSERT INTO downloaders (name, kind, base_url, created_at, updated_at) \
         VALUES ('alpha', 'qbittorrent', 'http://localhost:8080', 1, 1)",
    )
    .execute(database.pool())
    .await;
    assert!(
        duplicate_case.is_err(),
        "lower(name) unique index must reject"
    );
    let second_default = sqlx::query(
        "INSERT INTO downloaders (name, kind, base_url, is_default, created_at, updated_at) \
         VALUES ('Beta', 'transmission', 'http://localhost:9091', 1, 1, 1)",
    )
    .execute(database.pool())
    .await;
    assert!(
        second_default.is_err(),
        "partial unique index must allow at most one default"
    );
    let bad_kind = sqlx::query(
        "INSERT INTO downloaders (name, kind, base_url, created_at, updated_at) \
         VALUES ('Gamma', 'deluge', 'http://localhost:8112', 1, 1)",
    )
    .execute(database.pool())
    .await;
    assert!(bad_kind.is_err(), "kind CHECK must reject unknown kinds");

    database.close().await;
}

#[tokio::test]
async fn downloader_crud_lists_default_switching_and_redaction() {
    let (database, _dir, _db_path) = test_database("downloader-crud").await;
    let vault = test_vault(0x21);
    let repo = DownloaderRepo::new(database.pool().clone(), vault.clone());

    let mut alpha = new_downloader("  Alpha  ");
    alpha.base_url = "  http://localhost:8080  ".to_owned();
    alpha.password = Some("alpha-password-secret".to_owned());
    let alpha = repo.create(&alpha).await.expect("create alpha");
    assert_eq!(alpha.name, "Alpha");
    assert_eq!(alpha.base_url, "http://localhost:8080");
    assert_eq!(alpha.kind, DownloaderKind::Qbittorrent);
    assert_eq!(alpha.username.as_deref(), Some("admin"));
    assert_eq!(alpha.password.as_deref(), Some("alpha-password-secret"));
    assert_eq!(alpha.default_save_path.as_deref(), Some("/downloads"));
    assert_eq!(alpha.default_category.as_deref(), Some("movies"));
    assert_eq!(alpha.default_tags, ["4k", "hdr"]);
    assert!(!alpha.is_default);
    assert!(alpha.is_active);
    assert_eq!(alpha.timeout_secs, 15);
    assert!(alpha.created_at > 1_600_000_000);
    assert_eq!(alpha.created_at, alpha.updated_at);

    let rendered = format!("{alpha:?}");
    assert!(!rendered.contains("alpha-password-secret"));
    assert!(rendered.contains("[REDACTED]"));
    let serialized = serde_json::to_string(&alpha).expect("serialize record");
    assert!(serialized.contains("\"password\":\"[REDACTED]\""));
    let expected_order = [
        "\"id\":",
        "\"name\":",
        "\"kind\":",
        "\"base_url\":",
        "\"username\":",
        "\"password\":",
        "\"default_save_path\":",
        "\"default_category\":",
        "\"default_tags\":",
        "\"is_default\":",
        "\"is_active\":",
        "\"timeout_secs\":",
        "\"created_at\":",
        "\"updated_at\":",
    ];
    let mut cursor = 0;
    for key in expected_order {
        let found = serialized[cursor..]
            .find(key)
            .unwrap_or_else(|| panic!("field {key} missing or out of order"));
        cursor += found + key.len();
    }
    let value = serde_json::to_value(&alpha).expect("serialize value");
    assert_eq!(value["password"], "[REDACTED]");
    assert_eq!(value["kind"], "qbittorrent");
    assert_eq!(value["default_tags"][0], "4k");

    let mut beta = new_downloader("Beta");
    beta.kind = DownloaderKind::Transmission;
    beta.base_url = "https://transmission.example.com/rpc".to_owned();
    beta.is_default = true;
    beta.password = Some("beta-password-secret".to_owned());
    let beta = repo.create(&beta).await.expect("create beta");
    assert!(beta.is_default);

    let mut gamma = new_downloader("Gamma");
    gamma.is_default = true;
    gamma.password = None;
    let gamma = repo.create(&gamma).await.expect("create gamma");
    assert!(gamma.is_default);
    assert!(gamma.password.is_none());

    let reloaded = repo
        .get_by_id(alpha.id)
        .await
        .expect("get")
        .expect("exists");
    assert!(
        !reloaded.is_default,
        "creating a new default must clear the previous default"
    );
    let reloaded = repo.get_by_id(beta.id).await.expect("get").expect("exists");
    assert!(!reloaded.is_default);
    let defaults: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloaders WHERE is_default = 1")
        .fetch_one(database.pool())
        .await
        .expect("default count");
    assert_eq!(defaults, 1);
    let default = repo
        .get_default_active()
        .await
        .expect("default")
        .expect("exists");
    assert_eq!(default.id, gamma.id);

    let mut conflicting = new_downloader("GAMMA");
    conflicting.is_default = true;
    assert!(matches!(
        repo.create(&conflicting).await,
        Err(StorageError::DownloaderNameConflict(_))
    ));
    let default = repo
        .get_default_active()
        .await
        .expect("default")
        .expect("exists");
    assert_eq!(
        default.id, gamma.id,
        "a failed create must not clear the previous default"
    );

    assert_eq!(repo.list_all().await.expect("list all").len(), 3);
    assert_eq!(repo.list_active().await.expect("list active").len(), 3);
    let (page, total) = repo.list_page(1, 2).await.expect("page 1");
    assert_eq!(total, 3);
    assert_eq!(
        page.iter()
            .map(|downloader| downloader.id)
            .collect::<Vec<_>>(),
        [alpha.id, beta.id]
    );
    let (page, total) = repo.list_page(2, 2).await.expect("page 2");
    assert_eq!(total, 3);
    assert_eq!(
        page.iter()
            .map(|downloader| downloader.id)
            .collect::<Vec<_>>(),
        [gamma.id]
    );

    sqlx::query("UPDATE downloaders SET updated_at = 1 WHERE id = ?")
        .bind(alpha.id)
        .execute(database.pool())
        .await
        .expect("reset updated_at");
    let updated = repo
        .update(
            alpha.id,
            &DownloaderPatch {
                name: Some("  Delta  ".to_owned()),
                kind: Some(DownloaderKind::Transmission),
                base_url: Some(" https://delta.example.com/rpc ".to_owned()),
                username: Some(None),
                password: Some(Some("[REDACTED]".to_owned())),
                default_save_path: Some(Some("/data".to_owned())),
                default_category: Some(None),
                default_tags: Some(vec!["tv".to_owned()]),
                path_mappings: None,
                is_default: Some(true),
                is_active: Some(false),
                timeout_secs: Some(30),
            },
            false,
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.name, "Delta");
    assert_eq!(updated.kind, DownloaderKind::Transmission);
    assert_eq!(updated.base_url, "https://delta.example.com/rpc");
    assert_eq!(updated.username, None);
    assert_eq!(updated.password.as_deref(), Some("alpha-password-secret"));
    assert_eq!(updated.default_save_path.as_deref(), Some("/data"));
    assert_eq!(updated.default_category, None);
    assert_eq!(updated.default_tags, ["tv"]);
    assert!(updated.is_default);
    assert!(!updated.is_active);
    assert_eq!(updated.timeout_secs, 30);
    assert!(updated.updated_at > 1);
    assert_eq!(updated.created_at, alpha.created_at);
    let reloaded = repo
        .get_by_id(gamma.id)
        .await
        .expect("get")
        .expect("exists");
    assert!(!reloaded.is_default);
    let defaults: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloaders WHERE is_default = 1")
        .fetch_one(database.pool())
        .await
        .expect("default count");
    assert_eq!(defaults, 1);

    let active = repo.list_active().await.expect("list active");
    assert_eq!(active.len(), 2);
    assert!(active.iter().all(|downloader| downloader.id != alpha.id));
    assert!(
        repo.get_default_active().await.expect("default").is_none(),
        "inactive default must not be returned"
    );

    let reactivated = repo
        .update(
            alpha.id,
            &DownloaderPatch {
                is_active: Some(true),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("reactivate")
        .expect("exists");
    assert!(reactivated.is_active);
    assert_eq!(
        repo.get_default_active()
            .await
            .expect("default")
            .expect("exists")
            .id,
        alpha.id
    );

    let cleared = repo
        .update(
            alpha.id,
            &DownloaderPatch {
                is_default: Some(false),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("clear default")
        .expect("exists");
    assert!(!cleared.is_default);
    assert!(
        repo.get_default_active().await.expect("default").is_none(),
        "zero defaults is allowed after explicitly clearing the only default"
    );
    let defaults: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloaders WHERE is_default = 1")
        .fetch_one(database.pool())
        .await
        .expect("default count");
    assert_eq!(defaults, 0);

    assert!(
        repo.update(9_999, &DownloaderPatch::default(), false)
            .await
            .expect("update missing")
            .is_none()
    );
    assert!(repo.delete(alpha.id).await.expect("delete"));
    assert!(!repo.delete(alpha.id).await.expect("delete again"));
    assert!(repo.get_by_id(alpha.id).await.expect("get").is_none());
    assert_eq!(repo.list_all().await.expect("list").len(), 2);

    database.close().await;
}

#[tokio::test]
async fn downloader_password_is_encrypted_at_rest_and_aad_bound() {
    let (database, _dir, db_path) = test_database("downloader-encryption").await;
    let vault = test_vault(0x31);
    let repo = DownloaderRepo::new(database.pool().clone(), vault.clone());
    let secret = "downloader-password-super-secret-value";
    let mut new = new_downloader("Encrypted");
    new.password = Some(secret.to_owned());
    let created = repo.create(&new).await.expect("create");

    let raw: Option<String> = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(created.id)
        .fetch_one(database.pool())
        .await
        .expect("raw password");
    let ciphertext = raw.expect("ciphertext present");
    assert!(ciphertext.starts_with(CIPHERTEXT_PREFIX));
    assert!(!ciphertext.contains(secret));
    assert_eq!(
        vault
            .decrypt_field("downloaders", "password", created.id, &ciphertext)
            .expect("correct AAD decrypts"),
        secret
    );
    assert!(
        vault
            .decrypt_field("sites", "password", created.id, &ciphertext)
            .is_err()
    );
    assert!(
        vault
            .decrypt_field("downloaders", "password", created.id + 1, &ciphertext)
            .is_err()
    );
    assert!(
        vault
            .decrypt_field("downloaders", "cookie", created.id, &ciphertext)
            .is_err()
    );

    // Force a fresh WAL frame after the ciphertext write, then scan db + wal + shm.
    let mut second = new_downloader("ForcedWrite");
    second.password = Some("second-downloader-password-value".to_owned());
    repo.create(&second).await.expect("create second");
    let on_disk = read_sidecars(&db_path);
    assert!(
        !contains(&on_disk, secret),
        "plaintext password must not reach sqlite db/wal/shm"
    );
    assert!(!contains(&on_disk, "second-downloader-password-value"));
    assert!(contains(&on_disk, "enc:v1:"));
    database.close().await;
}

#[tokio::test]
async fn downloader_password_tamper_wrong_key_and_cross_row_copy_fail_closed() {
    let (database, _dir, _db_path) = test_database("downloader-aad").await;
    let vault = test_vault(0x41);
    let repo = DownloaderRepo::new(database.pool().clone(), vault.clone());
    let mut first = new_downloader("First");
    first.password = Some("first-password-secret".to_owned());
    let first = repo.create(&first).await.expect("first");
    let mut second = new_downloader("Second");
    second.password = Some("second-password-secret".to_owned());
    let second = repo.create(&second).await.expect("second");

    let first_cipher: String = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(first.id)
        .fetch_one(database.pool())
        .await
        .expect("first cipher");
    let second_cipher: String = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(second.id)
        .fetch_one(database.pool())
        .await
        .expect("second cipher");

    // Cross-row ciphertext copy must fail AAD binding.
    sqlx::query("UPDATE downloaders SET password = ? WHERE id = ?")
        .bind(&first_cipher)
        .bind(second.id)
        .execute(database.pool())
        .await
        .expect("copy ciphertext");
    assert!(matches!(
        repo.get_by_id(second.id).await,
        Err(StorageError::Encryption(_))
    ));
    sqlx::query("UPDATE downloaders SET password = ? WHERE id = ?")
        .bind(&second_cipher)
        .bind(second.id)
        .execute(database.pool())
        .await
        .expect("restore ciphertext");
    assert_eq!(
        repo.get_by_id(second.id)
            .await
            .expect("get")
            .expect("exists")
            .password
            .as_deref(),
        Some("second-password-secret")
    );

    // Wrong vault key must fail closed.
    let wrong_repo = DownloaderRepo::new(database.pool().clone(), test_vault(0x42));
    assert!(matches!(
        wrong_repo.get_by_id(first.id).await,
        Err(StorageError::Encryption(_))
    ));
    assert!(matches!(
        wrong_repo.list_all().await,
        Err(StorageError::Encryption(_))
    ));

    // Tampered ciphertext must fail closed.
    let mut tampered = first_cipher.clone().into_bytes();
    let last = tampered.len() - 1;
    tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).expect("ASCII ciphertext");
    sqlx::query("UPDATE downloaders SET password = ? WHERE id = ?")
        .bind(&tampered)
        .bind(first.id)
        .execute(database.pool())
        .await
        .expect("tamper ciphertext");
    assert!(matches!(
        repo.get_by_id(first.id).await,
        Err(StorageError::Encryption(_))
    ));

    // Raw plaintext in the password column must never be returned as plaintext.
    sqlx::query("UPDATE downloaders SET password = 'plaintext-password' WHERE id = ?")
        .bind(first.id)
        .execute(database.pool())
        .await
        .expect("write plaintext");
    assert!(matches!(
        repo.get_by_id(first.id).await,
        Err(StorageError::Encryption(_))
    ));
    database.close().await;
}

#[tokio::test]
async fn downloader_password_patch_keeps_on_redacted_or_missing_and_clears_on_null() {
    let (database, _dir, _db_path) = test_database("downloader-patch").await;
    let vault = test_vault(0x51);
    let repo = DownloaderRepo::new(database.pool().clone(), vault.clone());
    let mut new = new_downloader("Patched");
    new.password = Some("original-password".to_owned());
    let created = repo.create(&new).await.expect("create");
    assert_eq!(created.password.as_deref(), Some("original-password"));
    let original_cipher: String =
        sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("original cipher");

    let kept = repo
        .update(
            created.id,
            &DownloaderPatch {
                password: None,
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(kept.password.as_deref(), Some("original-password"));
    let cipher: String = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(created.id)
        .fetch_one(database.pool())
        .await
        .expect("cipher after None");
    assert_eq!(cipher, original_cipher);

    let kept = repo
        .update(
            created.id,
            &DownloaderPatch {
                password: Some(Some("[REDACTED]".to_owned())),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(kept.password.as_deref(), Some("original-password"));
    let cipher: String = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(created.id)
        .fetch_one(database.pool())
        .await
        .expect("cipher after REDACTED");
    assert_eq!(cipher, original_cipher);

    let changed = repo
        .update(
            created.id,
            &DownloaderPatch {
                password: Some(Some("replacement-password".to_owned())),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(changed.password.as_deref(), Some("replacement-password"));
    let new_cipher: String = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(created.id)
        .fetch_one(database.pool())
        .await
        .expect("new cipher");
    assert_ne!(new_cipher, original_cipher);
    assert!(new_cipher.starts_with(CIPHERTEXT_PREFIX));
    assert_eq!(
        vault
            .decrypt_field("downloaders", "password", created.id, &new_cipher)
            .expect("decrypt replacement"),
        "replacement-password"
    );

    let cleared = repo
        .update(
            created.id,
            &DownloaderPatch {
                password: Some(None),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(cleared.password, None);
    let raw: Option<String> = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(created.id)
        .fetch_one(database.pool())
        .await
        .expect("raw after clear");
    assert!(raw.is_none());

    // Creating with an empty password stores NULL (no ciphertext).
    let mut empty = new_downloader("EmptyPassword");
    empty.password = Some(String::new());
    let empty = repo.create(&empty).await.expect("create empty password");
    assert_eq!(empty.password, None);
    let raw: Option<String> = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(empty.id)
        .fetch_one(database.pool())
        .await
        .expect("raw empty password");
    assert!(raw.is_none());

    assert!(
        repo.update(
            9_999,
            &DownloaderPatch {
                password: Some(Some("missing".to_owned())),
                ..DownloaderPatch::default()
            },
            false
        )
        .await
        .expect("update missing")
        .is_none()
    );
    database.close().await;
}

#[tokio::test]
async fn downloader_name_conflict_is_case_insensitive_and_names_are_trimmed() {
    let (database, _dir, _db_path) = test_database("downloader-names").await;
    let repo = DownloaderRepo::new(database.pool().clone(), test_vault(0x52));
    repo.create(&new_downloader("Alpha")).await.expect("alpha");
    assert!(matches!(
        repo.create(&new_downloader("alpha")).await,
        Err(StorageError::DownloaderNameConflict(_))
    ));
    assert!(matches!(
        repo.create(&new_downloader(" ALPHA ")).await,
        Err(StorageError::DownloaderNameConflict(_))
    ));
    let beta = repo
        .create(&new_downloader("  Beta  "))
        .await
        .expect("beta");
    assert_eq!(beta.name, "Beta");
    assert!(matches!(
        repo.update(
            beta.id,
            &DownloaderPatch {
                name: Some("alpha".to_owned()),
                ..DownloaderPatch::default()
            },
            false
        )
        .await,
        Err(StorageError::DownloaderNameConflict(_))
    ));
    let renamed = repo
        .update(
            beta.id,
            &DownloaderPatch {
                name: Some("  BETA  ".to_owned()),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("rename own row")
        .expect("exists");
    assert_eq!(renamed.name, "BETA");

    let blank = new_downloader("   ");
    assert!(matches!(
        repo.create(&blank).await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(matches!(
        repo.update(
            beta.id,
            &DownloaderPatch {
                name: Some("   ".to_owned()),
                ..DownloaderPatch::default()
            },
            false
        )
        .await,
        Err(StorageError::InvalidData(_))
    ));
    assert_eq!(
        repo.get_by_id(beta.id)
            .await
            .expect("get")
            .expect("exists")
            .name,
        "BETA"
    );
    database.close().await;
}

#[tokio::test]
async fn downloader_base_url_and_tag_validation_reject_invalid_input() {
    let (database, _dir, _db_path) = test_database("downloader-validation").await;
    let repo = DownloaderRepo::new(database.pool().clone(), test_vault(0x53));
    for bad in [
        "http://user:pass@localhost:8080",
        "http://@localhost:8080",
        "http://localhost:8080/?x=1",
        "http://localhost:8080/#frag",
        "http://localhost:8080/bad\u{0007}path",
        "ftp://localhost:8080",
        "localhost:8080",
        "http://",
        "http:///path",
        "",
    ] {
        assert!(
            validate_downloader_base_url(bad).is_err(),
            "expected invalid base_url: {bad:?}"
        );
        let mut candidate = new_downloader("Bad");
        candidate.base_url = bad.to_owned();
        assert!(
            matches!(
                repo.create(&candidate).await,
                Err(StorageError::InvalidData(_))
            ),
            "expected create to reject base_url: {bad:?}"
        );
    }
    for good in [
        "http://localhost:8080",
        "https://qb.example.com:8443/",
        "http://127.0.0.1:8080/",
        " http://localhost:8080 ",
    ] {
        assert!(
            validate_downloader_base_url(good).is_ok(),
            "expected valid base_url: {good:?}"
        );
    }
    let mut good = new_downloader("Good");
    good.base_url = " https://qb.example.com:8443/ ".to_owned();
    let created = repo.create(&good).await.expect("valid url");
    assert_eq!(created.base_url, "https://qb.example.com:8443/");
    assert!(matches!(
        repo.update(
            created.id,
            &DownloaderPatch {
                base_url: Some("http://user@host".to_owned()),
                ..DownloaderPatch::default()
            },
            false
        )
        .await,
        Err(StorageError::InvalidData(_))
    ));

    let mut too_many = new_downloader("TooMany");
    too_many.default_tags = (0..65).map(|index| format!("tag-{index}")).collect();
    assert!(matches!(
        repo.create(&too_many).await,
        Err(StorageError::InvalidData(_))
    ));
    let mut too_long = new_downloader("TooLong");
    too_long.default_tags = vec!["x".repeat(129)];
    assert!(matches!(
        repo.create(&too_long).await,
        Err(StorageError::InvalidData(_))
    ));
    let mut control = new_downloader("Control");
    control.default_tags = vec!["bad\u{0007}tag".to_owned()];
    assert!(matches!(
        repo.create(&control).await,
        Err(StorageError::InvalidData(_))
    ));

    let mut boundary = new_downloader("Boundary");
    boundary.default_tags = (0..64).map(|index| format!("{index:0>128}")).collect();
    let boundary = repo
        .create(&boundary)
        .await
        .expect("boundary tags accepted");
    assert_eq!(boundary.default_tags.len(), 64);
    assert!(
        boundary
            .default_tags
            .iter()
            .all(|tag| tag.chars().count() == 128)
    );
    let raw_tags: String = sqlx::query_scalar("SELECT default_tags FROM downloaders WHERE id = ?")
        .bind(boundary.id)
        .fetch_one(database.pool())
        .await
        .expect("raw default_tags");
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&raw_tags).expect("canonical tags JSON"),
        boundary.default_tags
    );
    database.close().await;
}

#[tokio::test]
async fn downloader_invalid_raw_json_fails_closed() {
    let (database, _dir, _db_path) = test_database("downloader-json").await;
    let repo = DownloaderRepo::new(database.pool().clone(), test_vault(0x54));
    let created = repo.create(&new_downloader("Json")).await.expect("create");
    sqlx::query("UPDATE downloaders SET default_tags = 'not-json' WHERE id = ?")
        .bind(created.id)
        .execute(database.pool())
        .await
        .expect("corrupt default_tags");
    assert!(matches!(
        repo.get_by_id(created.id).await,
        Err(StorageError::InvalidData(_))
    ));
    database.close().await;
}

#[tokio::test]
async fn download_task_upsert_is_idempotent_and_keeps_first_owner_and_created_at() {
    let (database, _dir, _db_path) = test_database("task-upsert").await;
    let alice = insert_user(&database, "alice").await;
    let bob = insert_user(&database, "bob").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x61));
    let downloader = downloaders
        .create(&new_downloader("Primary"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let hash = info_hash('a');

    let mut first = new_task(downloader.id, alice, &hash);
    first.title = "First.Title".to_owned();
    first.media_type = MediaType::Tv;
    first.media_source = Some("douban".to_owned());
    first.season = Some(2);
    first.episodes = Some("1-10".to_owned());
    first.tags = vec!["tv".to_owned(), "1080p".to_owned()];
    first.size_bytes = 2048;
    first.status = DownloadStatus::Downloading;
    let created = tasks.upsert(&first).await.expect("first upsert");
    assert_eq!(created.downloader_id, downloader.id);
    assert_eq!(created.user_id, alice);
    assert_eq!(created.info_hash, hash);
    assert_eq!(created.title, "First.Title");
    assert_eq!(created.site_id, None);
    assert_eq!(created.site_name.as_deref(), Some("Site"));
    assert_eq!(created.media_type, MediaType::Tv);
    assert_eq!(created.media_source.as_deref(), Some("douban"));
    assert_eq!(created.media_id.as_deref(), Some("12345"));
    assert_eq!(created.season, Some(2));
    assert_eq!(created.episodes.as_deref(), Some("1-10"));
    assert_eq!(created.save_path.as_deref(), Some("/downloads"));
    assert_eq!(created.category.as_deref(), Some("movies"));
    assert_eq!(created.tags, ["tv", "1080p"]);
    assert_eq!(created.size_bytes, 2048);
    assert_eq!(created.status, DownloadStatus::Downloading);
    assert!(created.created_at > 1_600_000_000);
    assert_eq!(created.created_at, created.updated_at);

    sqlx::query("UPDATE download_tasks SET created_at = 111, updated_at = 111 WHERE id = ?")
        .bind(created.id)
        .execute(database.pool())
        .await
        .expect("pin timestamps");

    let mut second = new_task(downloader.id, bob, &hash);
    second.title = "Second.Title".to_owned();
    second.media_type = MediaType::Music;
    second.media_source = None;
    second.media_id = None;
    second.season = None;
    second.episodes = None;
    second.save_path = None;
    second.category = None;
    second.tags = vec!["flac".to_owned()];
    second.size_bytes = 4096;
    second.status = DownloadStatus::Seeding;
    let conflict = tasks
        .upsert(&second)
        .await
        .expect_err("foreign upsert must conflict");
    assert!(matches!(conflict, StorageError::Conflict(_)));
    let unchanged = tasks
        .get_by_key(downloader.id, &hash)
        .await
        .expect("read task")
        .expect("task exists");
    assert_eq!(unchanged.title, "First.Title");
    assert_eq!(unchanged.user_id, alice);
    assert_eq!(unchanged.updated_at, 111, "conflict must be zero-write");
    second.user_id = alice;
    let updated = tasks.upsert(&second).await.expect("same-owner upsert");
    assert_eq!(updated.id, created.id, "same key must reuse the row");
    assert_eq!(updated.user_id, alice, "owner must be preserved");
    assert_eq!(updated.created_at, 111, "created_at must be preserved");
    assert!(updated.updated_at > 111);
    assert_eq!(updated.title, "Second.Title");
    assert_eq!(updated.media_type, MediaType::Music);
    assert_eq!(updated.media_source, None);
    assert_eq!(updated.media_id, None);
    assert_eq!(updated.season, None);
    assert_eq!(updated.episodes, None);
    assert_eq!(updated.save_path, None);
    assert_eq!(updated.category, None);
    assert_eq!(updated.tags, ["flac"]);
    assert_eq!(updated.size_bytes, 4096);
    assert_eq!(updated.status, DownloadStatus::Seeding);

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks")
        .fetch_one(database.pool())
        .await
        .expect("task count");
    assert_eq!(count, 1, "unique key must prevent duplicate rows");

    let other_downloader = downloaders
        .create(&new_downloader("Secondary"))
        .await
        .expect("second downloader");
    let other = tasks
        .upsert(&new_task(other_downloader.id, bob, &hash))
        .await
        .expect("same hash on another downloader");
    assert_ne!(other.id, created.id);
    assert_eq!(other.user_id, bob);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks")
        .fetch_one(database.pool())
        .await
        .expect("task count");
    assert_eq!(count, 2);

    let mut takeover = new_task(downloader.id, bob, &hash);
    takeover.title = "Takeover.Title".to_owned();
    let taken = tasks
        .upsert_owned(&takeover, true)
        .await
        .expect("explicit takeover");
    assert_eq!(taken.user_id, bob);
    assert_eq!(taken.title, "Takeover.Title");
    assert_eq!(taken.created_at, 111, "takeover preserves created_at");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks")
        .fetch_one(database.pool())
        .await
        .expect("task count");
    assert_eq!(count, 2, "takeover must not insert a duplicate row");

    let invalid_hashes = vec![
        "abc".to_owned(),
        "A".repeat(40),
        "a".repeat(39),
        "a".repeat(63),
        "g".repeat(40),
        "a".repeat(65),
        String::new(),
    ];
    for bad_hash in &invalid_hashes {
        assert!(
            matches!(
                tasks
                    .upsert(&new_task(downloader.id, alice, bad_hash))
                    .await,
                Err(StorageError::InvalidData(_))
            ),
            "expected invalid info_hash: {bad_hash:?}"
        );
    }
    let long_hash = "b".repeat(64);
    let accepted = tasks
        .upsert(&new_task(downloader.id, alice, &long_hash))
        .await
        .expect("64-char hash accepted");
    assert_eq!(accepted.info_hash, long_hash);

    let mut bad_source = new_task(downloader.id, alice, &info_hash('c'));
    bad_source.media_source = Some("imdb".to_owned());
    assert!(matches!(
        tasks.upsert(&bad_source).await,
        Err(StorageError::InvalidData(_))
    ));
    let mut bad_tags = new_task(downloader.id, alice, &info_hash('d'));
    bad_tags.tags = vec!["x".repeat(129)];
    assert!(matches!(
        tasks.upsert(&bad_tags).await,
        Err(StorageError::InvalidData(_))
    ));
    database.close().await;
}

#[tokio::test]
async fn upsert_merges_media_fields_and_keeps_season_only_for_same_media() {
    let (database, _dir, _db_path) = test_database("task-merge-media").await;
    let alice = insert_user(&database, "alice").await;
    let downloader = DownloaderRepo::new(database.pool().clone(), test_vault(0x64))
        .create(&new_downloader("MergeMedia"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let show = (MediaType::Tv, Some("tmdb"), Some("show-1"), Some(2));
    let mut cases = Vec::new();
    // 每个字段都试没带、一样、不一样。
    for media_type in [MediaType::Unknown, MediaType::Tv, MediaType::Movie] {
        for source in [None, Some("tmdb"), Some("douban")] {
            for id in [None, Some("show-1"), Some("show-2")] {
                for season in [None, Some(2), Some(3)] {
                    let pushed = (media_type, source, id, season);
                    let same_media = media_type != MediaType::Movie
                        && source != Some("douban")
                        && id != Some("show-2");
                    let expected = if same_media {
                        (show.0, show.1, show.2, season.or(show.3))
                    } else {
                        pushed
                    };
                    cases.push((show, pushed, expected));
                }
            }
        }
    }
    // 原来缺的由新任务补上，不算换了媒体。
    let pushed = (show.0, show.1, show.2, None);
    for (media_type, source, id) in [
        (MediaType::Unknown, show.1, show.2),
        (MediaType::Unknown, None, None),
        (MediaType::Tv, None, None),
    ] {
        cases.push(((media_type, source, id, show.3), pushed, show));
    }

    for (index, (stored, pushed, expected)) in cases.into_iter().enumerate() {
        let task = |(media_type, source, id, season): (_, Option<&str>, Option<&str>, _)| {
            let mut task = new_task(downloader.id, alice, &format!("{index:040x}"));
            task.media_type = media_type;
            task.media_source = source.map(str::to_owned);
            task.media_id = id.map(str::to_owned);
            task.season = season;
            task
        };
        tasks.upsert(&task(stored)).await.expect("first push");
        let merged = tasks.upsert(&task(pushed)).await.expect("second push");
        assert_eq!(
            (
                merged.media_type,
                merged.media_source.as_deref(),
                merged.media_id.as_deref(),
                merged.season
            ),
            expected,
            "{stored:?} then {pushed:?}"
        );
    }
    database.close().await;
}

#[tokio::test]
async fn has_tv_submission_matches_lowercase_normalized_media_id() {
    let (database, _dir, _db_path) = test_database("task-tv-submission").await;
    let alice = insert_user(&database, "alice").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x62));
    let downloader = downloaders
        .create(&new_downloader("Submission"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let mut task = new_task(downloader.id, alice, &info_hash('e'));
    task.media_type = MediaType::Tv;
    task.media_source = Some("tmdb".to_owned());
    task.media_id = Some("abc-123".to_owned());
    task.season = Some(2);
    tasks.upsert(&task).await.expect("task insert");

    assert!(
        tasks
            .has_tv_submission(alice, "tmdb", "ABC-123", 2)
            .await
            .expect("lookup"),
        "subscription media_id may keep uppercase while tasks store lowercase"
    );
    assert!(
        !tasks
            .has_tv_submission(alice, "tmdb", "ABC-123", 1)
            .await
            .expect("lookup"),
        "different season must not match"
    );
    assert!(
        !tasks
            .has_tv_submission(alice, "douban", "ABC-123", 2)
            .await
            .expect("lookup"),
        "different source must not match"
    );
    let bob = insert_user(&database, "bob").await;
    let mut movie = new_task(downloader.id, bob, &info_hash('f'));
    movie.media_type = MediaType::Movie;
    movie.media_source = Some("tmdb".to_owned());
    movie.media_id = Some("abc-123".to_owned());
    movie.season = Some(2);
    tasks.upsert(&movie).await.expect("movie task insert");
    assert!(
        !tasks
            .has_tv_submission(bob, "tmdb", "ABC-123", 2)
            .await
            .expect("lookup"),
        "a manual movie download carrying a season must not block a season pack"
    );
    database.close().await;
}

#[tokio::test]
async fn concurrent_foreign_upsert_keeps_only_winner_and_never_overwrites_metadata() {
    let (database, _dir, _db_path) = test_database("task-upsert-race").await;
    let alice = insert_user(&database, "alice").await;
    let bob = insert_user(&database, "bob").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x63));
    let downloader = downloaders
        .create(&new_downloader("Race"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let hash = info_hash('b');
    let mut alice_task = new_task(downloader.id, alice, &hash);
    alice_task.title = "Alice.Title".to_owned();
    alice_task.save_path = Some("/alice".to_owned());
    alice_task.category = Some("alice".to_owned());
    alice_task.tags = vec!["alice".to_owned()];
    alice_task.status = DownloadStatus::Downloading;
    let mut bob_task = new_task(downloader.id, bob, &hash);
    bob_task.title = "Bob.Title".to_owned();
    bob_task.save_path = Some("/bob".to_owned());
    bob_task.category = Some("bob".to_owned());
    bob_task.tags = vec!["bob".to_owned()];
    bob_task.status = DownloadStatus::Seeding;

    let (alice_result, bob_result) =
        tokio::join!(tasks.upsert(&alice_task), tasks.upsert(&bob_task));
    let alice_won = match (alice_result, bob_result) {
        (Ok(record), Err(StorageError::Conflict(_))) => {
            assert_eq!(record.user_id, alice);
            true
        }
        (Err(StorageError::Conflict(_)), Ok(record)) => {
            assert_eq!(record.user_id, bob);
            false
        }
        (alice_result, bob_result) => panic!(
            "expected exactly one winner and one conflict: alice={alice_result:?} bob={bob_result:?}"
        ),
    };
    let stored = tasks
        .get_by_key(downloader.id, &hash)
        .await
        .expect("read task")
        .expect("task exists");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks")
        .fetch_one(database.pool())
        .await
        .expect("task count");
    assert_eq!(count, 1);
    if alice_won {
        assert_eq!(stored.user_id, alice);
        assert_eq!(stored.title, "Alice.Title");
        assert_eq!(stored.save_path.as_deref(), Some("/alice"));
        assert_eq!(stored.category.as_deref(), Some("alice"));
        assert_eq!(stored.tags, ["alice"]);
        assert_eq!(stored.status, DownloadStatus::Downloading);
    } else {
        assert_eq!(stored.user_id, bob);
        assert_eq!(stored.title, "Bob.Title");
        assert_eq!(stored.save_path.as_deref(), Some("/bob"));
        assert_eq!(stored.category.as_deref(), Some("bob"));
        assert_eq!(stored.tags, ["bob"]);
        assert_eq!(stored.status, DownloadStatus::Seeding);
    }
}

#[tokio::test]
async fn download_task_listing_orders_by_created_at_desc_and_filters_by_user() {
    let (database, _dir, _db_path) = test_database("task-listing").await;
    let alice = insert_user(&database, "alice").await;
    let bob = insert_user(&database, "bob").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x62));
    let downloader = downloaders
        .create(&new_downloader("Primary"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let mut created_ids = Vec::new();
    for (index, (user, created_at)) in [
        (alice, 100_i64),
        (bob, 150),
        (alice, 200),
        (bob, 250),
        (alice, 300),
    ]
    .into_iter()
    .enumerate()
    {
        let hash = format!("{index:0>40}");
        let task = tasks
            .upsert(&new_task(downloader.id, user, &hash))
            .await
            .expect("task");
        sqlx::query("UPDATE download_tasks SET created_at = ? WHERE id = ?")
            .bind(created_at)
            .bind(task.id)
            .execute(database.pool())
            .await
            .expect("set created_at");
        created_ids.push(task.id);
    }

    let (page, total) = tasks.list_page(None, 1, 2).await.expect("all page 1");
    assert_eq!(total, 5);
    assert_eq!(
        page.iter().map(|task| task.created_at).collect::<Vec<_>>(),
        [300, 250]
    );
    let (page, total) = tasks.list_page(None, 2, 2).await.expect("all page 2");
    assert_eq!(total, 5);
    assert_eq!(
        page.iter().map(|task| task.created_at).collect::<Vec<_>>(),
        [200, 150]
    );
    let (page, total) = tasks.list_page(None, 3, 2).await.expect("all page 3");
    assert_eq!(total, 5);
    assert_eq!(
        page.iter().map(|task| task.created_at).collect::<Vec<_>>(),
        [100]
    );

    let (page, total) = tasks
        .list_page(Some(alice), 1, 10)
        .await
        .expect("alice page");
    assert_eq!(total, 3);
    assert_eq!(
        page.iter().map(|task| task.created_at).collect::<Vec<_>>(),
        [300, 200, 100]
    );
    assert!(page.iter().all(|task| task.user_id == alice));
    let (page, total) = tasks.list_page(Some(bob), 1, 1).await.expect("bob page");
    assert_eq!(total, 2);
    assert_eq!(
        page.iter().map(|task| task.created_at).collect::<Vec<_>>(),
        [250]
    );
    assert_eq!(page[0].user_id, bob);
    let (page, total) = tasks
        .list_page(Some(9_999), 1, 10)
        .await
        .expect("unknown user");
    assert_eq!(total, 0);
    assert!(page.is_empty());

    let scoped = tasks.list_for_scope(None, 3).await.expect("scope all");
    assert_eq!(
        scoped
            .iter()
            .map(|task| task.created_at)
            .collect::<Vec<_>>(),
        [300, 250, 200]
    );
    let scoped = tasks
        .list_for_scope(Some(alice), 2)
        .await
        .expect("scope alice");
    assert_eq!(
        scoped
            .iter()
            .map(|task| task.created_at)
            .collect::<Vec<_>>(),
        [300, 200]
    );
    let scoped = tasks
        .list_for_scope(Some(bob), 0)
        .await
        .expect("scope zero");
    assert!(scoped.is_empty());
    let scoped = tasks
        .list_for_scope(Some(alice), 100)
        .await
        .expect("scope alice all");
    assert_eq!(scoped.len(), 3);

    // created_at ties break by id DESC.
    sqlx::query("UPDATE download_tasks SET created_at = 500")
        .execute(database.pool())
        .await
        .expect("tie created_at");
    let tied = tasks.list_for_scope(None, 10).await.expect("tied order");
    let tied_ids: Vec<i64> = tied.iter().map(|task| task.id).collect();
    let mut expected_ids = created_ids;
    expected_ids.sort_unstable_by(|left, right| right.cmp(left));
    assert_eq!(tied_ids, expected_ids);
    database.close().await;
}

#[tokio::test]
async fn download_task_update_status_fields_and_delete_round_trip() {
    let (database, _dir, _db_path) = test_database("task-update").await;
    let alice = insert_user(&database, "alice").await;
    let bob = insert_user(&database, "bob").await;
    let site = insert_site(&database, "site.example.com").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x63));
    let downloader = downloaders
        .create(&new_downloader("Primary"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let hash = info_hash('d');
    let mut new = new_task(downloader.id, alice, &hash);
    new.site_id = Some(site);
    let created = tasks.upsert(&new).await.expect("task");
    assert_eq!(created.site_id, Some(site));

    sqlx::query("UPDATE download_tasks SET updated_at = 1 WHERE id = ?")
        .bind(created.id)
        .execute(database.pool())
        .await
        .expect("reset updated_at");
    let updated = tasks
        .update_status(
            downloader.id,
            &hash,
            alice,
            created.id,
            DownloadStatus::Completed,
        )
        .await
        .expect("status")
        .expect("exists");
    assert_eq!(updated.status, DownloadStatus::Completed);
    assert!(updated.updated_at > 1);
    assert_eq!(updated.title, created.title);
    assert_eq!(updated.tags, created.tags);
    assert!(
        tasks
            .update_status(
                downloader.id,
                &info_hash('e'),
                alice,
                created.id,
                DownloadStatus::Failed
            )
            .await
            .expect("missing status")
            .is_none()
    );

    sqlx::query("UPDATE download_tasks SET updated_at = 1 WHERE id = ?")
        .bind(created.id)
        .execute(database.pool())
        .await
        .expect("reset updated_at");
    let patched = tasks
        .update_fields(
            downloader.id,
            &hash,
            alice,
            created.id,
            &DownloadTaskPatch {
                title: Some("Renamed".to_owned()),
                site_id: Some(None),
                site_name: Some(Some("New Site".to_owned())),
                media_type: Some(MediaType::Collection),
                media_source: Some(None),
                media_id: Some(Some("999".to_owned())),
                season: Some(Some(3)),
                episodes: Some(Some("1-12".to_owned())),
                save_path: Some(None),
                category: Some(Some("tv".to_owned())),
                tags: Some(vec!["hevc".to_owned()]),
                size_bytes: Some(777),
                status: Some(DownloadStatus::Paused),
            },
        )
        .await
        .expect("patch")
        .expect("exists");
    assert_eq!(patched.title, "Renamed");
    assert_eq!(patched.site_id, None);
    assert_eq!(patched.site_name.as_deref(), Some("New Site"));
    assert_eq!(patched.media_type, MediaType::Collection);
    assert_eq!(patched.media_source, None);
    assert_eq!(patched.media_id.as_deref(), Some("999"));
    assert_eq!(patched.season, Some(3));
    assert_eq!(patched.episodes.as_deref(), Some("1-12"));
    assert_eq!(patched.save_path, None);
    assert_eq!(patched.category.as_deref(), Some("tv"));
    assert_eq!(patched.tags, ["hevc"]);
    assert_eq!(patched.size_bytes, 777);
    assert_eq!(patched.status, DownloadStatus::Paused);
    assert!(patched.updated_at > 1);
    assert_eq!(patched.created_at, created.created_at);

    let preserved = tasks
        .update_fields(
            downloader.id,
            &hash,
            alice,
            created.id,
            &DownloadTaskPatch::default(),
        )
        .await
        .expect("empty patch")
        .expect("exists");
    assert_eq!(preserved.title, "Renamed");
    assert_eq!(preserved.media_type, MediaType::Collection);
    assert_eq!(preserved.tags, ["hevc"]);
    assert_eq!(preserved.status, DownloadStatus::Paused);
    assert_eq!(preserved.site_name.as_deref(), Some("New Site"));

    sqlx::query("UPDATE download_tasks SET updated_at = 1 WHERE id = ?")
        .bind(created.id)
        .execute(database.pool())
        .await
        .expect("reset updated_at");
    let refreshed = tasks
        .update_fields(
            downloader.id,
            &hash,
            alice,
            created.id,
            &DownloadTaskPatch::default(),
        )
        .await
        .expect("empty patch")
        .expect("exists");
    assert!(refreshed.updated_at > 1, "updated_at is always refreshed");

    assert!(
        tasks
            .update_status(
                downloader.id,
                &hash,
                bob,
                created.id,
                DownloadStatus::Failed
            )
            .await
            .expect("wrong owner status")
            .is_none()
    );
    assert!(
        tasks
            .update_status(
                downloader.id,
                &hash,
                alice,
                created.id + 999,
                DownloadStatus::Failed
            )
            .await
            .expect("wrong id status")
            .is_none()
    );
    assert!(
        tasks
            .update_fields(
                downloader.id,
                &hash,
                bob,
                created.id,
                &DownloadTaskPatch {
                    title: Some("Hijack".to_owned()),
                    ..DownloadTaskPatch::default()
                },
            )
            .await
            .expect("wrong owner patch")
            .is_none()
    );
    assert!(
        tasks
            .update_fields(
                downloader.id,
                &hash,
                alice,
                created.id + 999,
                &DownloadTaskPatch {
                    title: Some("Hijack".to_owned()),
                    ..DownloadTaskPatch::default()
                },
            )
            .await
            .expect("wrong id patch")
            .is_none()
    );
    let unchanged = tasks
        .get_by_key(downloader.id, &hash)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.title, "Renamed");
    assert_eq!(unchanged.status, DownloadStatus::Paused);
    assert_eq!(unchanged.tags, ["hevc"]);

    assert!(matches!(
        tasks
            .update_fields(
                downloader.id,
                &hash,
                alice,
                created.id,
                &DownloadTaskPatch {
                    media_source: Some(Some("imdb".to_owned())),
                    ..DownloadTaskPatch::default()
                },
            )
            .await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(matches!(
        tasks
            .update_fields(
                downloader.id,
                &hash,
                alice,
                created.id,
                &DownloadTaskPatch {
                    tags: Some(vec!["x".repeat(129)]),
                    ..DownloadTaskPatch::default()
                },
            )
            .await,
        Err(StorageError::InvalidData(_))
    ));
    assert!(
        tasks
            .update_fields(
                downloader.id,
                &info_hash('f'),
                alice,
                created.id,
                &DownloadTaskPatch::default()
            )
            .await
            .expect("missing patch")
            .is_none()
    );

    assert!(
        tasks
            .delete_by_key(downloader.id, &hash)
            .await
            .expect("delete")
    );
    assert!(
        !tasks
            .delete_by_key(downloader.id, &hash)
            .await
            .expect("delete again")
    );
    assert!(
        tasks
            .get_by_key(downloader.id, &hash)
            .await
            .expect("get")
            .is_none()
    );
    let bob_task = tasks
        .upsert(&new_task(downloader.id, bob, &hash))
        .await
        .expect("bob recreate");
    assert!(
        tasks
            .update_status(
                downloader.id,
                &hash,
                alice,
                created.id,
                DownloadStatus::Paused
            )
            .await
            .expect("stale status")
            .is_none()
    );
    assert!(
        tasks
            .update_fields(
                downloader.id,
                &hash,
                alice,
                created.id,
                &DownloadTaskPatch {
                    title: Some("Stale".to_owned()),
                    ..DownloadTaskPatch::default()
                },
            )
            .await
            .expect("stale patch")
            .is_none()
    );
    let bob_after = tasks
        .get_by_key(downloader.id, &hash)
        .await
        .expect("get")
        .expect("bob task");
    assert_eq!(bob_after.id, bob_task.id);
    assert_eq!(bob_after.user_id, bob);
    assert_eq!(bob_after.title, bob_task.title);
    assert_eq!(bob_after.status, bob_task.status);
    assert_eq!(bob_after.tags, bob_task.tags);
    database.close().await;
}

#[tokio::test]
async fn download_task_migrate_info_hash_is_atomic_and_preserves_identity() {
    let (database, _dir, _db_path) = test_database("task-migrate").await;
    let alice = insert_user(&database, "alice").await;
    let bob = insert_user(&database, "bob").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x65));
    let downloader = downloaders
        .create(&new_downloader("Primary"))
        .await
        .expect("downloader");
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let old_hash = info_hash('a');
    let new_hash = info_hash('b');
    let created = tasks
        .upsert(&new_task(downloader.id, alice, &old_hash))
        .await
        .expect("task");
    sqlx::query("UPDATE download_tasks SET created_at = 123, updated_at = 123 WHERE id = ?")
        .bind(created.id)
        .execute(database.pool())
        .await
        .expect("pin timestamps");

    assert!(
        tasks
            .migrate_info_hash(downloader.id, &old_hash, &new_hash, bob, created.id)
            .await
            .expect("wrong owner lookup")
            .is_none(),
        "wrong owner must not migrate"
    );
    assert!(
        tasks
            .migrate_info_hash(downloader.id, &old_hash, &new_hash, alice, created.id + 1)
            .await
            .expect("wrong task lookup")
            .is_none(),
        "wrong task id must not migrate"
    );
    let unchanged = tasks
        .get_by_key(downloader.id, &old_hash)
        .await
        .expect("read old")
        .expect("old row remains");
    assert_eq!(unchanged.info_hash, old_hash);
    assert_eq!(unchanged.updated_at, 123);

    let migrated = tasks
        .migrate_info_hash(downloader.id, &old_hash, &new_hash, alice, created.id)
        .await
        .expect("migrate")
        .expect("migrated row");
    assert_eq!(migrated.id, created.id);
    assert_eq!(migrated.user_id, alice);
    assert_eq!(migrated.info_hash, new_hash);
    assert_eq!(migrated.alternate_hash.as_deref(), Some(old_hash.as_str()));
    assert_eq!(migrated.created_at, 123, "created_at must be preserved");
    assert!(migrated.updated_at > 123);
    assert!(
        tasks
            .get_by_key(downloader.id, &old_hash)
            .await
            .expect("read old key")
            .is_none()
    );
    assert_eq!(
        tasks
            .get_by_key(downloader.id, &new_hash)
            .await
            .expect("read new key")
            .expect("new row")
            .id,
        created.id
    );
    assert_eq!(
        tasks
            .get_by_key_or_alias(downloader.id, &old_hash)
            .await
            .expect("read old alias")
            .expect("alias row")
            .id,
        created.id
    );
    let idempotent = tasks
        .migrate_info_hash(downloader.id, &old_hash, &new_hash, alice, created.id)
        .await
        .expect("idempotent migrate")
        .expect("already migrated row");
    assert_eq!(idempotent.id, created.id);
    assert_eq!(idempotent.info_hash, new_hash);
    assert_eq!(
        idempotent.alternate_hash.as_deref(),
        Some(old_hash.as_str())
    );
    assert!(matches!(
        tasks
            .migrate_info_hash(downloader.id, &new_hash, &new_hash, alice, created.id)
            .await,
        Err(StorageError::InvalidData(_))
    ));

    let other_old = info_hash('c');
    let other = tasks
        .upsert(&new_task(downloader.id, bob, &other_old))
        .await
        .expect("other owner task");
    let conflict = tasks
        .migrate_info_hash(downloader.id, &new_hash, &other_old, alice, created.id)
        .await
        .expect_err("occupied target must conflict");
    assert!(matches!(conflict, StorageError::Conflict(_)));
    assert_eq!(
        tasks
            .get_by_key(downloader.id, &new_hash)
            .await
            .expect("read source")
            .expect("source remains")
            .id,
        created.id
    );
    assert_eq!(
        tasks
            .get_by_key(downloader.id, &other_old)
            .await
            .expect("read target")
            .expect("target remains")
            .id,
        other.id
    );

    let same_user_old = info_hash('d');
    let second = tasks
        .upsert(&new_task(downloader.id, alice, &same_user_old))
        .await
        .expect("second own task");
    let conflict = tasks
        .migrate_info_hash(downloader.id, &new_hash, &same_user_old, alice, created.id)
        .await
        .expect_err("same-owner occupied target must conflict");
    assert!(matches!(conflict, StorageError::Conflict(_)));
    assert_eq!(
        tasks
            .get_by_key(downloader.id, &same_user_old)
            .await
            .expect("read second")
            .expect("second remains")
            .id,
        second.id
    );

    let alias_old = info_hash('e');
    let alias_task = tasks
        .upsert(&new_task(downloader.id, bob, &alias_old))
        .await
        .expect("alias owner task");
    let conflict = tasks
        .migrate_info_hash(downloader.id, &alias_old, &old_hash, bob, alias_task.id)
        .await
        .expect_err("target occupied by another task alternate_hash must conflict");
    assert!(matches!(conflict, StorageError::Conflict(_)));
    assert_eq!(
        tasks
            .get_by_key(downloader.id, &alias_old)
            .await
            .expect("read alias source")
            .expect("alias source remains")
            .id,
        alias_task.id
    );
    assert_eq!(
        tasks
            .get_by_key_or_alias(downloader.id, &old_hash)
            .await
            .expect("read target alias")
            .expect("target alias remains")
            .id,
        created.id
    );

    let mut update_via_alias = new_task(downloader.id, alice, &old_hash);
    update_via_alias.title = "Updated.Via.Alias".to_owned();
    let upserted = tasks
        .upsert_owned(&update_via_alias, false)
        .await
        .expect("upsert via alias");
    assert_eq!(
        upserted.id, created.id,
        "alias upsert must not insert a row"
    );
    assert_eq!(upserted.info_hash, new_hash);
    assert_eq!(upserted.alternate_hash.as_deref(), Some(old_hash.as_str()));
    assert_eq!(upserted.title, "Updated.Via.Alias");
    assert_eq!(upserted.created_at, 123);
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks WHERE downloader_id = ?")
            .bind(downloader.id)
            .fetch_one(database.pool())
            .await
            .expect("task count");
    assert_eq!(count, 4);
    database.close().await;
}

#[tokio::test]
async fn download_task_cascades_with_downloader_and_user_and_nulls_site() {
    let (database, _dir, _db_path) = test_database("task-cascade").await;
    let alice = insert_user(&database, "alice").await;
    let bob = insert_user(&database, "bob").await;
    let site = insert_site(&database, "site.example.com").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(0x64));
    let first_downloader = downloaders
        .create(&new_downloader("First"))
        .await
        .expect("first");
    let second_downloader = downloaders
        .create(&new_downloader("Second"))
        .await
        .expect("second");
    let tasks = DownloadTaskRepo::new(database.pool().clone());

    let mut with_site = new_task(first_downloader.id, alice, &info_hash('1'));
    with_site.site_id = Some(site);
    with_site.site_name = Some("Site".to_owned());
    let t1 = tasks.upsert(&with_site).await.expect("t1");
    let t2 = tasks
        .upsert(&new_task(first_downloader.id, alice, &info_hash('2')))
        .await
        .expect("t2");
    let mut other = new_task(second_downloader.id, bob, &info_hash('3'));
    other.site_id = Some(site);
    other.site_name = Some("Site".to_owned());
    let t3 = tasks.upsert(&other).await.expect("t3");

    assert!(
        downloaders
            .delete(first_downloader.id)
            .await
            .expect("delete downloader")
    );
    assert!(
        tasks
            .get_by_key(first_downloader.id, &t1.info_hash)
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        tasks
            .get_by_key(first_downloader.id, &t2.info_hash)
            .await
            .expect("get")
            .is_none()
    );
    let remaining = tasks
        .get_by_key(second_downloader.id, &t3.info_hash)
        .await
        .expect("get")
        .expect("t3 remains");
    assert_eq!(remaining.site_id, Some(site));

    sqlx::query("DELETE FROM sites WHERE id = ?")
        .bind(site)
        .execute(database.pool())
        .await
        .expect("delete site");
    let remaining = tasks
        .get_by_key(second_downloader.id, &t3.info_hash)
        .await
        .expect("get")
        .expect("t3 remains");
    assert_eq!(remaining.site_id, None, "site deletion must SET NULL");
    assert_eq!(remaining.site_name.as_deref(), Some("Site"));
    assert_eq!(remaining.title, t3.title);

    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(bob)
        .execute(database.pool())
        .await
        .expect("delete user");
    assert!(
        tasks
            .get_by_key(second_downloader.id, &t3.info_hash)
            .await
            .expect("get")
            .is_none()
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks")
        .fetch_one(database.pool())
        .await
        .expect("task count");
    assert_eq!(count, 0);

    let t4 = tasks
        .upsert(&new_task(second_downloader.id, alice, &info_hash('4')))
        .await
        .expect("t4");
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(alice)
        .execute(database.pool())
        .await
        .expect("delete alice");
    assert!(
        tasks
            .get_by_key(second_downloader.id, &t4.info_hash)
            .await
            .expect("get")
            .is_none()
    );
    database.close().await;
}

#[tokio::test]
async fn credential_migration_backfills_and_validates_downloader_password() {
    let (database, _dir, _db_path) = test_database("downloader-credential-migration").await;
    let vault = test_vault(0x71);
    let plaintext = "legacy-downloader-password-plaintext";
    let result = sqlx::query(
        "INSERT INTO downloaders (name, kind, base_url, password, created_at, updated_at) \
         VALUES ('Legacy', 'qbittorrent', 'http://localhost:8080', ?, 1, 1)",
    )
    .bind(plaintext)
    .execute(database.pool())
    .await
    .expect("plaintext downloader");
    let id = result.last_insert_rowid();

    database
        .migrate_credentials(&vault)
        .await
        .expect("backfill succeeds");
    let raw: Option<String> = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(id)
        .fetch_one(database.pool())
        .await
        .expect("raw password");
    let raw = raw.expect("ciphertext");
    assert!(raw.starts_with(CIPHERTEXT_PREFIX));
    assert!(!raw.contains(plaintext));
    assert_eq!(
        vault
            .decrypt_field("downloaders", "password", id, &raw)
            .expect("decrypts"),
        plaintext
    );

    // After backfill completion, a plaintext downloader password fails closed.
    let tampered = "tampered-downloader-password-plaintext";
    let tampered_id = sqlx::query(
        "INSERT INTO downloaders (name, kind, base_url, password, created_at, updated_at) \
         VALUES ('Tampered', 'transmission', 'http://localhost:9091', ?, 1, 1)",
    )
    .bind(tampered)
    .execute(database.pool())
    .await
    .expect("tampered downloader")
    .last_insert_rowid();
    let error = database
        .migrate_credentials(&vault)
        .await
        .expect_err("plaintext after done must fail");
    assert!(
        matches!(error, StorageError::Encryption(_)),
        "unexpected error: {error:?}"
    );
    let raw: Option<String> = sqlx::query_scalar("SELECT password FROM downloaders WHERE id = ?")
        .bind(tampered_id)
        .fetch_one(database.pool())
        .await
        .expect("raw tampered");
    assert_eq!(
        raw.as_deref(),
        Some(tampered),
        "fail-closed must not rewrite plaintext"
    );

    sqlx::query("DELETE FROM downloaders WHERE id = ?")
        .bind(tampered_id)
        .execute(database.pool())
        .await
        .expect("remove tampered");
    let wrong_vault = test_vault(0x72);
    let error = database
        .migrate_credentials(&wrong_vault)
        .await
        .expect_err("wrong key must fail");
    assert!(
        matches!(error, StorageError::Encryption(_)),
        "unexpected error: {error:?}"
    );
    database.close().await;
}

#[test]
fn downloader_and_status_enums_round_trip_through_str_and_serde() {
    for kind in DownloaderKind::ALL {
        assert_eq!(
            kind.as_str().parse::<DownloaderKind>().expect("parse kind"),
            kind
        );
        assert_eq!(kind.to_string(), kind.as_str());
        let json = serde_json::to_string(&kind).expect("serialize kind");
        assert_eq!(json, format!("\"{}\"", kind.as_str()));
        let back: DownloaderKind = serde_json::from_str(&json).expect("deserialize kind");
        assert_eq!(back, kind);
    }
    assert_eq!(DownloaderKind::Qbittorrent.as_str(), "qbittorrent");
    assert_eq!(DownloaderKind::Transmission.as_str(), "transmission");
    assert!("Qbittorrent".parse::<DownloaderKind>().is_err());
    assert!("deluge".parse::<DownloaderKind>().is_err());

    for status in DownloadStatus::ALL {
        assert_eq!(
            status
                .as_str()
                .parse::<DownloadStatus>()
                .expect("parse status"),
            status
        );
        assert_eq!(status.to_string(), status.as_str());
        let json = serde_json::to_string(&status).expect("serialize status");
        assert_eq!(json, format!("\"{}\"", status.as_str()));
        let back: DownloadStatus = serde_json::from_str(&json).expect("deserialize status");
        assert_eq!(back, status);
    }
    assert_eq!(DownloadStatus::Queued.as_str(), "queued");
    assert_eq!(DownloadStatus::Downloading.as_str(), "downloading");
    assert_eq!(DownloadStatus::Paused.as_str(), "paused");
    assert_eq!(DownloadStatus::Seeding.as_str(), "seeding");
    assert_eq!(DownloadStatus::Completed.as_str(), "completed");
    assert_eq!(DownloadStatus::Failed.as_str(), "failed");
    assert_eq!(DownloadStatus::Deleted.as_str(), "deleted");
    assert!("unknown".parse::<DownloadStatus>().is_err());
}

#[test]
fn new_downloader_and_patch_debug_redact_password() {
    let mut new = new_downloader("Redacted");
    new.password = Some("new-downloader-password-secret".to_owned());
    let rendered = format!("{new:?}");
    assert!(!rendered.contains("new-downloader-password-secret"));
    assert!(rendered.contains("[REDACTED]"));

    let patch = DownloaderPatch {
        password: Some(Some("patch-password-secret".to_owned())),
        ..DownloaderPatch::default()
    };
    let rendered = format!("{patch:?}");
    assert!(!rendered.contains("patch-password-secret"));
    assert!(rendered.contains("[REDACTED]"));

    let clear = DownloaderPatch {
        password: Some(None),
        ..DownloaderPatch::default()
    };
    let rendered = format!("{clear:?}");
    assert!(rendered.contains("password: Some(None)"));

    let empty = NewDownloader {
        password: None,
        ..new_downloader("Empty")
    };
    let rendered = format!("{empty:?}");
    assert!(rendered.contains("password: None"));
}

#[tokio::test]
async fn path_mappings_validation_normalization_and_persistence() {
    let (database, _dir, _db_path) = test_database("path-mappings").await;
    let repo = DownloaderRepo::new(database.pool().clone(), test_vault(0x51));

    let mut new = new_downloader("Mapped");
    new.path_mappings = vec![
        DownloaderPathMapping {
            remote_prefix: " /downloads/ ".to_owned(),
            local_prefix: "/media/library/".to_owned(),
        },
        DownloaderPathMapping {
            remote_prefix: "C:\\Downloads\\".to_owned(),
            local_prefix: "D:\\Media\\".to_owned(),
        },
    ];
    let created = repo.create(&new).await.expect("create mapped downloader");
    assert_eq!(
        created.path_mappings,
        vec![
            DownloaderPathMapping {
                remote_prefix: "/downloads".to_owned(),
                local_prefix: "/media/library".to_owned(),
            },
            DownloaderPathMapping {
                remote_prefix: "C:/Downloads".to_owned(),
                local_prefix: "D:/Media".to_owned(),
            },
        ]
    );
    let json = serde_json::to_value(&created).expect("serialize record");
    assert_eq!(json["path_mappings"][0]["remote_prefix"], "/downloads");
    assert_eq!(json["password"], "[REDACTED]");
    assert!(!json.to_string().contains("downloader-password-secret"));

    let replaced = repo
        .update(
            created.id,
            &DownloaderPatch {
                path_mappings: Some(vec![DownloaderPathMapping {
                    remote_prefix: "/remote".to_owned(),
                    local_prefix: "/local".to_owned(),
                }]),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("replace mappings")
        .expect("exists");
    assert_eq!(
        replaced.path_mappings,
        vec![DownloaderPathMapping {
            remote_prefix: "/remote".to_owned(),
            local_prefix: "/local".to_owned(),
        }]
    );

    let kept = repo
        .update(created.id, &DownloaderPatch::default(), false)
        .await
        .expect("keep mappings")
        .expect("exists");
    assert_eq!(kept.path_mappings, replaced.path_mappings);

    let cleared = repo
        .update(
            created.id,
            &DownloaderPatch {
                path_mappings: Some(Vec::new()),
                ..DownloaderPatch::default()
            },
            false,
        )
        .await
        .expect("clear mappings")
        .expect("exists");
    assert!(cleared.path_mappings.is_empty());

    assert!(
        serde_json::from_str::<DownloaderPathMapping>(
            r#"{"remote_prefix":"/a","local_prefix":"/b","extra":1}"#
        )
        .is_err(),
        "unknown mapping fields must be rejected"
    );

    let invalid_cases: Vec<Vec<DownloaderPathMapping>> = vec![
        vec![DownloaderPathMapping {
            remote_prefix: "../escape".to_owned(),
            local_prefix: "/local".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "/remote".to_owned(),
            local_prefix: "/local/../other".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "/re\nmote".to_owned(),
            local_prefix: "/local".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "/downloads\n".to_owned(),
            local_prefix: "/local".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "/remote".to_owned(),
            local_prefix: "/lo\tcal".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "   ".to_owned(),
            local_prefix: "/local".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "/remote".to_owned(),
            local_prefix: "   ".to_owned(),
        }],
        vec![DownloaderPathMapping {
            remote_prefix: "x".repeat(4097),
            local_prefix: "/local".to_owned(),
        }],
        vec![
            DownloaderPathMapping {
                remote_prefix: "/remote/".to_owned(),
                local_prefix: "/a".to_owned(),
            },
            DownloaderPathMapping {
                remote_prefix: "/remote".to_owned(),
                local_prefix: "/b".to_owned(),
            },
        ],
        (0..65)
            .map(|index| DownloaderPathMapping {
                remote_prefix: format!("/remote-{index}"),
                local_prefix: format!("/local-{index}"),
            })
            .collect(),
    ];
    for (index, mappings) in invalid_cases.into_iter().enumerate() {
        let mut candidate = new_downloader("BadMapping");
        candidate.name = format!("BadMapping-{index}");
        candidate.path_mappings = mappings;
        let error = repo
            .create(&candidate)
            .await
            .expect_err("invalid path mappings must be rejected");
        assert!(
            matches!(error, StorageError::InvalidData(_)),
            "unexpected error for case {index}: {error:?}"
        );
    }

    let mut max_allowed = new_downloader("MaxMappings");
    max_allowed.path_mappings = (0..64)
        .map(|index| DownloaderPathMapping {
            remote_prefix: format!("/remote-{index}"),
            local_prefix: format!("/local-{index}"),
        })
        .collect();
    let created_max = repo
        .create(&max_allowed)
        .await
        .expect("64 mappings are allowed");
    assert_eq!(created_max.path_mappings.len(), 64);

    database.close().await;
}

#[tokio::test]
async fn migrate_and_upsert_preserve_other_side_alternate_hash() {
    let (database, _dir, _db_path) = test_database("hybrid-alternate-migration").await;
    let downloaders = DownloaderRepo::new(database.pool().clone(), test_vault(1));
    let tasks = DownloadTaskRepo::new(database.pool().clone());
    let user_id = insert_user(&database, "hybrid-user").await;
    let downloader = downloaders
        .create(&new_downloader("HybridQb"))
        .await
        .expect("downloader");

    let v1 = info_hash('1');
    let v2_64 = format!("{}abcdef0123456789abcdef01", info_hash('2'));
    let v2_40 = v2_64[..40].to_owned();

    // Case 1: (v1, Some(v2_40)) -> migrate to v2_40 swaps cleanly instead of returning Conflict.
    let mut t1 = new_task(downloader.id, user_id, &v1);
    t1.alternate_hash = Some(v2_40.clone());
    let created = tasks.upsert_owned(&t1, false).await.expect("insert t1");
    assert_eq!(created.info_hash, v1);
    assert_eq!(created.alternate_hash.as_deref(), Some(v2_40.as_str()));

    let swapped = tasks
        .migrate_info_hash(downloader.id, &v1, &v2_40, user_id, created.id)
        .await
        .expect("swap must succeed")
        .expect("task exists");
    assert_eq!(swapped.info_hash, v2_40);
    assert_eq!(swapped.alternate_hash.as_deref(), Some(v1.as_str()));

    // Case 2: (v1_b, Some(v2_64_b)) -> migrate to v2_40_b preserves v1_b instead of keeping v2_64_b.
    let v1_b = info_hash('3');
    let v2_64_b = format!("{}0123456789abcdef01234567", info_hash('4'));
    let v2_40_b = v2_64_b[..40].to_owned();
    let mut t2 = new_task(downloader.id, user_id, &v1_b);
    t2.alternate_hash = Some(v2_64_b.clone());
    let created_b = tasks.upsert_owned(&t2, false).await.expect("insert t2");
    let migrated_b = tasks
        .migrate_info_hash(downloader.id, &v1_b, &v2_40_b, user_id, created_b.id)
        .await
        .expect("migrate b")
        .expect("task b exists");
    assert_eq!(migrated_b.info_hash, v2_40_b);
    assert_eq!(migrated_b.alternate_hash.as_deref(), Some(v1_b.as_str()));

    // Case 3: (v2_64_c, Some(v1_c)) -> migrate to v2_40_c keeps v1_c.
    let v1_c = info_hash('5');
    let v2_64_c = format!("{}fedcba9876543210fedcba98", info_hash('6'));
    let v2_40_c = v2_64_c[..40].to_owned();
    let mut t3 = new_task(downloader.id, user_id, &v2_64_c);
    t3.alternate_hash = Some(v1_c.clone());
    let created_c = tasks.upsert_owned(&t3, false).await.expect("insert t3");
    let migrated_c = tasks
        .migrate_info_hash(downloader.id, &v2_64_c, &v2_40_c, user_id, created_c.id)
        .await
        .expect("migrate c")
        .expect("task c exists");
    assert_eq!(migrated_c.info_hash, v2_40_c);
    assert_eq!(migrated_c.alternate_hash.as_deref(), Some(v1_c.as_str()));

    // Case 4: upsert matching via alternate_hash never self-aliases alternate_hash == info_hash.
    let v1_d = info_hash('7');
    let v2_40_d = info_hash('8');
    let t4 = new_task(downloader.id, user_id, &v2_40_d);
    let created_d = tasks.upsert_owned(&t4, false).await.expect("insert t4");
    assert!(created_d.alternate_hash.is_none());
    let mut t4_repush = new_task(downloader.id, user_id, &v1_d);
    t4_repush.alternate_hash = Some(v2_40_d.clone());
    let merged_d = tasks
        .upsert_owned(&t4_repush, false)
        .await
        .expect("repush t4");
    assert_eq!(merged_d.id, created_d.id);
    assert_eq!(merged_d.info_hash, v2_40_d);
    assert_eq!(merged_d.alternate_hash.as_deref(), Some(v1_d.as_str()));

    // Case 5 (Red-Team 4.2): fill_alternate_hash must not occupy another task's primary info_hash.
    let h_owner = info_hash('9');
    let h_other = info_hash('a');
    let owner_row = tasks
        .upsert_owned(&new_task(downloader.id, user_id, &h_owner), false)
        .await
        .expect("insert owner");
    let other_row = tasks
        .upsert_owned(&new_task(downloader.id, user_id, &h_other), false)
        .await
        .expect("insert other");
    let filled = tasks
        .fill_alternate_hash(
            downloader.id,
            &other_row.info_hash,
            user_id,
            other_row.id,
            &owner_row.info_hash,
        )
        .await
        .expect("fill_alternate_hash");
    assert!(
        !filled,
        "fill_alternate_hash must not write another task's info_hash as alternate_hash"
    );

    database.close().await;
}
