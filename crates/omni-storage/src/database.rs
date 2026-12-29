use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::error::StorageError;
use crate::vault::CredentialVault;

const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite 连接池与迁移入口。
#[derive(Debug, Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// 打开数据库、执行标准 SQLx 迁移并收紧数据库文件权限。
    ///
    /// 每个连接自动设置 WAL、`synchronous = NORMAL`、外键约束、5 秒
    /// `busy_timeout` 与 `create_if_missing(true)`。Unix 下将数据库及其
    /// `-wal`、`-shm` 文件权限收紧为 `0600`。
    pub async fn init(database_url: &str, max_connections: u32) -> Result<Self, StorageError> {
        let options = SqliteConnectOptions::from_str(database_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT)
            .pragma("secure_delete", "ON");
        let filename = options.get_filename().to_path_buf();
        reject_sqlite_symlinks(&filename)?;

        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections.max(1))
            .min_connections(0)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await?;

        let database = Self { pool };
        database.run_migrations().await?;
        tighten_sqlite_permissions(&filename)?;
        Ok(database)
    }

    /// 返回底层连接池，供仓储实现与集成测试使用。
    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// 执行 SQLite 连通性检查（`SELECT 1`）。
    pub async fn health_check(&self) -> Result<(), StorageError> {
        let _: i64 = sqlx::query_scalar("SELECT 1").fetch_one(&self.pool).await?;
        Ok(())
    }

    /// 回填旧明文/旧 AAD 凭据并清理旧页与 WAL；幂等，可在每次启动时调用。
    pub async fn migrate_credentials(&self, vault: &CredentialVault) -> Result<(), StorageError> {
        crate::credential_migration::run(&self.pool, vault).await
    }

    /// 关闭连接池并等待所有连接释放。
    pub async fn close(&self) {
        self.pool.close().await;
    }

    async fn run_migrations(&self) -> Result<(), StorageError> {
        let migrator = sqlx::migrate!("./migrations");
        reconcile_legacy_migration_checksums(&self.pool, &migrator).await?;
        migrator.run(&self.pool).await?;
        Ok(())
    }
}

const LEGACY_CHECKSUMS: &[(i64, &[u8])] = &[
    (
        1,
        &[
            0x5f, 0x64, 0xa3, 0x29, 0x62, 0x97, 0x68, 0xaa, 0xcf, 0x7b, 0xc3, 0xea, 0x3d, 0x7d,
            0x06, 0x52, 0xbc, 0x38, 0xdc, 0xa2, 0xc8, 0xd4, 0xf2, 0x4f, 0x3d, 0x66, 0xd7, 0x4b,
            0x96, 0x4e, 0xb9, 0x38, 0x53, 0x31, 0x37, 0xdc, 0x1c, 0x6f, 0x89, 0xe9, 0x05, 0xde,
            0x6a, 0xcb, 0xea, 0x16, 0x6f, 0xc3,
        ],
    ),
    (
        3,
        &[
            0x0f, 0x29, 0xe5, 0x30, 0x4b, 0xe0, 0x23, 0x34, 0x8c, 0x6b, 0xe7, 0x7e, 0x2d, 0xf4,
            0xb9, 0xeb, 0xa3, 0x0d, 0x41, 0x4d, 0x03, 0x0a, 0x44, 0x58, 0xcb, 0xec, 0x26, 0xd6,
            0x11, 0x78, 0x47, 0x7e, 0xa6, 0x70, 0xa2, 0x15, 0x84, 0xbd, 0xc5, 0x7b, 0xab, 0xcd,
            0xf5, 0x53, 0x78, 0x45, 0x3e, 0x66,
        ],
    ),
];

/// 旧版 0001/0003 迁移仅清理过注释；升级旧库前把已应用迁移的校验和
/// 对齐到当前嵌入版本，避免 SQLx 因注释差异拒绝启动。仅当数据库中的
/// 校验和精确等于历史版本时更新，其他漂移仍然 fail-closed。
async fn reconcile_legacy_migration_checksums(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), StorageError> {
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if table_exists == 0 {
        return Ok(());
    }
    for (version, legacy) in LEGACY_CHECKSUMS {
        let Some(migration) = migrator.iter().find(|item| item.version == *version) else {
            continue;
        };
        if migration.checksum.as_ref() == *legacy {
            continue;
        }
        sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ? AND checksum = ?")
            .bind(migration.checksum.as_ref())
            .bind(version)
            .bind(*legacy)
            .execute(pool)
            .await?;
    }
    Ok(())
}

fn sqlite_sidecar_path(filename: &Path, suffix: &str) -> PathBuf {
    let mut candidate_os = filename.as_os_str().to_os_string();
    candidate_os.push(suffix);
    PathBuf::from(candidate_os)
}

fn reject_sqlite_symlinks(filename: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::fs;

        if filename == Path::new(":memory:") || filename.as_os_str().is_empty() {
            return Ok(());
        }
        for suffix in ["", "-wal", "-shm"] {
            let candidate = sqlite_sidecar_path(filename, suffix);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(StorageError::InvalidData(format!(
                        "sqlite path {} must not be a symlink",
                        candidate.display()
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error)),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = filename;
    }
    Ok(())
}

fn tighten_sqlite_permissions(filename: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt as _;

        if filename == Path::new(":memory:") || filename.as_os_str().is_empty() {
            return Ok(());
        }
        for suffix in ["", "-wal", "-shm"] {
            let candidate = sqlite_sidecar_path(filename, suffix);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() {
                        return Err(StorageError::InvalidData(format!(
                            "sqlite path {} must not be a symlink",
                            candidate.display()
                        )));
                    }
                    if metadata.file_type().is_file() {
                        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))?;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error)),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = filename;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

    use super::{Database, LEGACY_CHECKSUMS};
    use crate::test_support::temp_dir;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    fn copy_legacy_migrations(target: &Path) {
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        for file in [
            "0001_initial.sql",
            "0002_metadata_cache.sql",
            "0003_sites_and_search.sql",
        ] {
            fs::copy(source_dir.join(file), target.join(file)).expect("legacy migration copied");
        }
    }

    async fn legacy_pool(db_path: &Path, migrations_dir: &Path) -> sqlx::SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("legacy database connects");
        sqlx::migrate::Migrator::new(migrations_dir)
            .await
            .expect("legacy migrator loads")
            .run(&pool)
            .await
            .expect("legacy migrations apply");
        pool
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
    async fn init_applies_pragmas_and_creates_route_a_schema() {
        let dir = temp_dir("pragmas");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(database.pool())
            .await
            .expect("journal_mode");
        assert_eq!(journal_mode.to_lowercase(), "wal");
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(database.pool())
            .await
            .expect("synchronous");
        assert_eq!(synchronous, 1);
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(database.pool())
            .await
            .expect("foreign_keys");
        assert_eq!(foreign_keys, 1);
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(database.pool())
            .await
            .expect("busy_timeout");
        assert_eq!(busy_timeout, 5_000);

        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN \
             ('users','system_settings','sites','site_statistics','metadata_cache','_sqlx_migrations') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("schema tables");
        assert_eq!(
            tables,
            [
                "_sqlx_migrations",
                "metadata_cache",
                "site_statistics",
                "sites",
                "system_settings",
                "users"
            ]
        );
        let old_tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('user','systemconfig','site','sitestatistic')",
        )
        .fetch_all(database.pool())
        .await
        .expect("old tables query");
        assert!(old_tables.is_empty());

        let migrations: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions");
        assert_eq!(migrations, [1, 2, 3, 4]);

        let user_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('users') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("users columns");
        assert_eq!(
            user_columns,
            [
                "id",
                "name",
                "email",
                "hashed_password",
                "is_active",
                "is_superuser",
                "avatar",
                "is_otp",
                "otp_secret",
                "permissions",
                "settings"
            ]
        );
        let site_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('sites') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("sites columns");
        assert_eq!(
            site_columns,
            [
                "id",
                "name",
                "domain",
                "url",
                "priority",
                "rss",
                "cookie",
                "ua",
                "apikey",
                "token",
                "filter",
                "note",
                "limit_interval",
                "limit_count",
                "limit_seconds",
                "timeout",
                "is_active",
                "updated_at"
            ]
        );
        let site_defaults: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT name, dflt_value FROM pragma_table_info('sites') WHERE name IN ('priority','timeout','is_active') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("site defaults");
        assert_eq!(
            site_defaults,
            [
                ("is_active".to_owned(), Some("1".to_owned())),
                ("priority".to_owned(), Some("1".to_owned())),
                ("timeout".to_owned(), Some("15".to_owned()))
            ]
        );
        let stat_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('site_statistics') ORDER BY cid",
        )
        .fetch_all(database.pool())
        .await
        .expect("stat columns");
        assert_eq!(
            stat_columns,
            [
                "id",
                "domain",
                "success",
                "fail",
                "seconds",
                "last_state",
                "updated_at",
                "note"
            ]
        );
        let cache_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('metadata_cache') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("cache columns");
        assert_eq!(
            cache_columns,
            ["cache_key", "payload", "expires_at", "updated_at"]
        );
        let settings_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('system_settings') ORDER BY cid",
        )
        .fetch_all(database.pool())
        .await
        .expect("settings columns");
        assert_eq!(settings_columns, ["key", "value"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&db_path)
                .expect("database file exists")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        database.health_check().await.expect("health check");
        database.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_database_path_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink-db");
        let target = dir.path().join("target.db");
        fs::write(&target, b"").expect("target file");
        let link = dir.path().join("link.db");
        symlink(&target, &link).expect("symlink");
        assert!(
            Database::init(&format!("sqlite://{}", link.display()), 1)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn health_check_fails_after_pool_closed() {
        let dir = temp_dir("closed");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("database initializes");
        database.close().await;
        assert!(database.health_check().await.is_err());
    }

    #[tokio::test]
    async fn upgrade_0001_to_0004_preserves_data_rekeys_credentials_and_scrubs_plaintext() {
        let dir = temp_dir("upgrade-route-a");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("upgrade-route-a-migrations");
        copy_legacy_migrations(legacy_migrations.path());

        let vault = CredentialVault::from_master_key(&[7_u8; 32]).expect("vault");
        let old_site_id = 1_i64;
        let old_rss = "https://legacy-rss.example/feed?token=rss-secret-value";
        let old_cookie = "legacy-cookie-secret-value";
        let old_apikey = "legacy-apikey-secret-value";
        let old_token = "legacy-token-secret-value";
        let old_note = "{\"schema\":\"legacy\"}";
        let legacy_secrets = [
            "legacy-api-token-value",
            "legacy-tmdb-key-value",
            "legacy-tmdb-bearer-value",
            "legacy-cookiecloud-key-value",
            "legacy-cookiecloud-password-value",
            "legacy-otp-secret-value",
            old_rss,
            old_cookie,
            old_apikey,
            old_token,
        ];

        {
            let pool = legacy_pool(&db_path, legacy_migrations.path()).await;
            let versions: Vec<i64> =
                sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                    .fetch_all(&pool)
                    .await
                    .expect("legacy versions");
            assert_eq!(versions, [1, 2, 3]);
            for (version, legacy) in LEGACY_CHECKSUMS {
                sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                    .bind(*legacy)
                    .bind(version)
                    .execute(&pool)
                    .await
                    .expect("legacy checksum installed");
            }

            sqlx::query(
                "INSERT INTO \"user\" (name, email, account_type, hashed_password, is_active, is_superuser, is_otp, otp_secret, notification_identity) \
                 VALUES ('legacy-user', 'legacy@example.com', 'local', '$argon2id$legacy', 1, 1, 1, 'legacy-otp-secret-value', 'notify')",
            )
            .execute(&pool)
            .await
            .expect("legacy user");

            for (key, value) in [
                ("API_TOKEN", json!("legacy-api-token-value")),
                ("TMDB_API_KEY", json!("legacy-tmdb-key-value")),
                ("TMDB_API_TOKEN", json!("legacy-tmdb-bearer-value")),
                ("TMDB_API_DOMAIN", json!("https://tmdb.example")),
                ("TMDB_LANGUAGE", json!("zh-CN")),
                ("DOUBAN_ENABLED", json!(true)),
                ("COOKIECLOUD_KEY", json!("legacy-cookiecloud-key-value")),
                (
                    "COOKIECLOUD_PASSWORD",
                    json!("legacy-cookiecloud-password-value"),
                ),
                ("COOKIECLOUD_HOST", json!("https://cc.example")),
                ("CUSTOM_SETTING", json!({"keep": true})),
                // 新命名空间已存在时优先于旧键。
                ("tmdb.api_key", json!("new-namespace-key-value")),
            ] {
                sqlx::query("INSERT INTO systemconfig (key, value) VALUES (?, ?)")
                    .bind(key)
                    .bind(value.to_string())
                    .execute(&pool)
                    .await
                    .expect("legacy setting");
            }

            let old_rss_cipher = vault
                .encrypt_field("site", "rss", old_site_id, old_rss)
                .expect("encrypt old rss");
            let old_cookie_cipher = vault
                .encrypt_field("site", "cookie", old_site_id, old_cookie)
                .expect("encrypt old cookie");
            let old_apikey_cipher = vault
                .encrypt_field("site", "apikey", old_site_id, old_apikey)
                .expect("encrypt old apikey");
            let old_token_cipher = vault
                .encrypt_field("site", "token", old_site_id, old_token)
                .expect("encrypt old token");
            let old_note_cipher = vault
                .encrypt_field("site", "note", old_site_id, old_note)
                .expect("encrypt old note");
            sqlx::query(
                "INSERT INTO site (id, name, domain, url, pri, rss, cookie, ua, apikey, token, proxy, \"filter\", render, \"public\", note, timeout, is_active, lst_mod_date, downloader) \
                 VALUES (?, 'Legacy', 'legacy.example.com', 'https://legacy.example.com', 5, ?, ?, 'LegacyUA', ?, ?, 1, '4K', 1, 1, ?, 30, 1, '2024-01-02 03:04:05', 'qb')",
            )
            .bind(old_site_id)
            .bind(&old_rss_cipher)
            .bind(&old_cookie_cipher)
            .bind(&old_apikey_cipher)
            .bind(&old_token_cipher)
            .bind(&old_note_cipher)
            .execute(&pool)
            .await
            .expect("legacy site");

            sqlx::query(
                "INSERT INTO sitestatistic (domain, success, fail, seconds, lst_state, lst_mod_date, note) VALUES \
                 ('legacy.example.com', 3, 1, 2, 0, '2024-01-02 03:04:05', '{\"s\":1}'), \
                 ('orphan.example.com', 9, 9, 9, 1, '2024-01-02 03:04:05', NULL)",
            )
            .execute(&pool)
            .await
            .expect("legacy stats");

            sqlx::query(
                "INSERT INTO metadata_cache (cache_key, provider, payload, expires_at, updated_at) \
                 VALUES ('legacy-key', 'tmdb', '{\"ok\":true}', 4102444800, 1700000000000)",
            )
            .execute(&pool)
            .await
            .expect("legacy cache");
            pool.close().await;
        }

        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("0004 applies");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions");
        assert_eq!(versions, [1, 2, 3, 4]);

        let user_row: (String, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT name, email, otp_secret, permissions FROM users WHERE name = 'legacy-user'",
        )
        .fetch_one(database.pool())
        .await
        .expect("legacy user preserved");
        assert_eq!(user_row.0, "legacy-user");
        assert_eq!(user_row.1.as_deref(), Some("legacy@example.com"));
        assert_eq!(user_row.2.as_deref(), Some("legacy-otp-secret-value"));
        assert_eq!(user_row.3, "{}");

        let settings: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("settings migrated");
        let keys: Vec<&str> = settings.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "CUSTOM_SETTING",
                "auth.api_token",
                "cookiecloud.host",
                "cookiecloud.key",
                "cookiecloud.password",
                "douban.enabled",
                "tmdb.api_key",
                "tmdb.base_url",
                "tmdb.bearer_token",
                "tmdb.language"
            ]
        );
        let tmdb_key = settings
            .iter()
            .find(|(key, _)| key == "tmdb.api_key")
            .and_then(|(_, value)| value.as_deref())
            .expect("new key wins");
        assert!(tmdb_key.contains("new-namespace-key-value"));
        let cookiecloud_host = settings
            .iter()
            .find(|(key, _)| key == "cookiecloud.host")
            .and_then(|(_, value)| value.clone())
            .expect("host present");
        assert_eq!(cookiecloud_host, "\"https://cc.example\"");

        let site_row: (i64, i64) =
            sqlx::query_as("SELECT priority, updated_at FROM sites WHERE id = ?")
                .bind(old_site_id)
                .fetch_one(database.pool())
                .await
                .expect("site migrated");
        assert_eq!(site_row.0, 5);
        let expected_epoch: i64 =
            sqlx::query_scalar("SELECT CAST(strftime('%s', '2024-01-02 03:04:05') AS INTEGER)")
                .fetch_one(database.pool())
                .await
                .expect("expected epoch");
        assert_eq!(site_row.1, expected_epoch);
        let stat_rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
            "SELECT domain, last_state, updated_at, success FROM site_statistics ORDER BY domain",
        )
        .fetch_all(database.pool())
        .await
        .expect("stats migrated");
        assert_eq!(stat_rows.len(), 1);
        assert_eq!(stat_rows[0].0, "legacy.example.com");
        assert_eq!(stat_rows[0].1, 0);
        assert_eq!(stat_rows[0].2, expected_epoch);
        assert_eq!(stat_rows[0].3, 3);

        let cache_row: (String, i64) = sqlx::query_as(
            "SELECT payload, updated_at FROM metadata_cache WHERE cache_key = 'legacy-key'",
        )
        .fetch_one(database.pool())
        .await
        .expect("cache migrated");
        assert_eq!(cache_row.0, "{\"ok\":true}");
        assert_eq!(cache_row.1, 1_700_000_000);

        database
            .migrate_credentials(&vault)
            .await
            .expect("credentials backfilled");

        let raw_settings: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT key, value FROM system_settings ORDER BY key")
                .fetch_all(database.pool())
                .await
                .expect("raw settings");
        for (key, value) in &raw_settings {
            if crate::is_sensitive_setting_key(key) {
                let raw = value.as_deref().expect("sensitive value present");
                assert!(
                    raw.starts_with(CIPHERTEXT_PREFIX),
                    "{key} must be encrypted"
                );
                for secret in legacy_secrets {
                    assert!(!raw.contains(secret), "{key} leaks {secret}");
                }
            }
        }
        let raw_otp: String =
            sqlx::query_scalar("SELECT otp_secret FROM users WHERE name = 'legacy-user'")
                .fetch_one(database.pool())
                .await
                .expect("raw otp");
        assert!(raw_otp.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw_otp.contains("legacy-otp-secret-value"));

        let raw_site: (String, String, String, String, String) =
            sqlx::query_as("SELECT rss, cookie, apikey, token, note FROM sites WHERE id = ?")
                .bind(old_site_id)
                .fetch_one(database.pool())
                .await
                .expect("raw site");
        for value in [
            &raw_site.0,
            &raw_site.1,
            &raw_site.2,
            &raw_site.3,
            &raw_site.4,
        ] {
            assert!(value.starts_with(CIPHERTEXT_PREFIX));
            for secret in legacy_secrets {
                assert!(!value.contains(secret));
            }
        }
        let site_repo = crate::SiteRepo::new(database.pool().clone(), vault.clone());
        let site = site_repo
            .get_by_id(old_site_id)
            .await
            .expect("rekeyed site decrypts")
            .expect("site exists");
        assert_eq!(site.rss.as_deref(), Some(old_rss));
        assert_eq!(site.cookie.as_deref(), Some(old_cookie));
        assert_eq!(site.apikey.as_deref(), Some(old_apikey));
        assert_eq!(site.token.as_deref(), Some(old_token));
        assert_eq!(
            site.note.as_ref().and_then(|v| v.get("schema")),
            Some(&json!("legacy"))
        );
        let settings_repo = crate::SystemSettingsRepo::new(database.pool().clone(), vault.clone());
        assert_eq!(
            settings_repo.get("auth.api_token").await.expect("setting"),
            Some(json!("legacy-api-token-value"))
        );
        assert_eq!(
            settings_repo.get("tmdb.api_key").await.expect("setting"),
            Some(json!("new-namespace-key-value"))
        );
        assert_eq!(
            settings_repo
                .get("cookiecloud.password")
                .await
                .expect("setting"),
            Some(json!("legacy-cookiecloud-password-value"))
        );
        let user_repo = crate::UserRepo::new(database.pool().clone(), vault.clone());
        let user = user_repo
            .get_by_name("legacy-user")
            .await
            .expect("user decrypts")
            .expect("user exists");
        assert_eq!(user.otp_secret.as_deref(), Some("legacy-otp-secret-value"));

        // 写入一次非敏感设置触发 WAL 帧生成，再扫描 db + wal + shm。
        settings_repo
            .set("tmdb.language", &json!("en-US"))
            .await
            .expect("write setting");
        let raw_disk = read_sidecars(&db_path);
        for secret in legacy_secrets {
            assert!(
                !contains(&raw_disk, secret),
                "plaintext credential {secret} remains in SQLite files"
            );
        }
        database.close().await;
    }
}
