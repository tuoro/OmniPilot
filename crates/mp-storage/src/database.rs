use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::error::StorageError;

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
            .busy_timeout(BUSY_TIMEOUT);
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

    /// 关闭连接池并等待所有连接释放。
    pub async fn close(&self) {
        self.pool.close().await;
    }

    async fn run_migrations(&self) -> Result<(), StorageError> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }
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

    use super::Database;
    use crate::test_support::temp_dir;

    #[tokio::test]
    async fn init_applies_pragmas_and_creates_tables() {
        let dir = temp_dir("pragmas");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(database.pool())
            .await
            .expect("journal_mode is queryable");
        assert_eq!(journal_mode.to_lowercase(), "wal");

        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(database.pool())
            .await
            .expect("synchronous is queryable");
        assert_eq!(synchronous, 1);

        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(database.pool())
            .await
            .expect("foreign_keys is queryable");
        assert_eq!(foreign_keys, 1);

        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(database.pool())
            .await
            .expect("busy_timeout is queryable");
        assert_eq!(busy_timeout, 5_000);

        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('user', 'systemconfig', '_sqlx_migrations', 'metadata_cache', 'site', 'sitestatistic') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("schema tables are queryable");
        assert_eq!(
            tables,
            [
                "_sqlx_migrations",
                "metadata_cache",
                "site",
                "sitestatistic",
                "systemconfig",
                "user"
            ]
        );

        let migrations: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions are queryable");
        assert_eq!(migrations, [1, 2, 3]);

        let cache_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('metadata_cache') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("metadata_cache columns are queryable");
        assert_eq!(
            cache_columns,
            [
                "cache_key",
                "provider",
                "payload",
                "expires_at",
                "updated_at"
            ]
        );

        let cache_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'metadata_cache' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("metadata_cache indexes are queryable");
        assert_eq!(cache_indexes, ["ix_metadata_cache_expires_at"]);

        let extra_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('user') WHERE name IN ('account_type', 'notification_identity') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("user columns are queryable");
        assert_eq!(extra_columns, ["account_type", "notification_identity"]);

        let site_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('site') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("site columns are queryable");
        assert_eq!(
            site_columns,
            [
                "id",
                "name",
                "domain",
                "url",
                "pri",
                "rss",
                "cookie",
                "ua",
                "apikey",
                "token",
                "proxy",
                "filter",
                "render",
                "public",
                "note",
                "limit_interval",
                "limit_count",
                "limit_seconds",
                "timeout",
                "is_active",
                "lst_mod_date",
                "downloader"
            ]
        );

        let site_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'site' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("site indexes are queryable");
        assert_eq!(site_indexes, ["ix_site_active_pri", "ux_site_domain"]);

        let site_domain_index: Vec<(String, i64)> = sqlx::query_as(
            "SELECT name, \"unique\" FROM pragma_index_list('site') WHERE name = 'ux_site_domain'",
        )
        .fetch_all(database.pool())
        .await
        .expect("site index metadata is queryable");
        assert_eq!(site_domain_index, [("ux_site_domain".to_owned(), 1)]);

        let site_defaults: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT name, dflt_value FROM pragma_table_info('site') WHERE name IN ('pri', 'timeout', 'is_active', 'proxy', 'render', 'public') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("site column defaults are queryable");
        assert_eq!(
            site_defaults,
            [
                ("is_active".to_owned(), Some("1".to_owned())),
                ("pri".to_owned(), Some("1".to_owned())),
                ("proxy".to_owned(), Some("0".to_owned())),
                ("public".to_owned(), Some("0".to_owned())),
                ("render".to_owned(), Some("0".to_owned())),
                ("timeout".to_owned(), Some("15".to_owned()))
            ]
        );

        let statistic_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('sitestatistic') ORDER BY cid")
                .fetch_all(database.pool())
                .await
                .expect("sitestatistic columns are queryable");
        assert_eq!(
            statistic_columns,
            [
                "id",
                "domain",
                "success",
                "fail",
                "seconds",
                "lst_state",
                "lst_mod_date",
                "note"
            ]
        );

        let statistic_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'sitestatistic' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("sitestatistic indexes are queryable");
        assert_eq!(statistic_indexes, ["ux_sitestatistic_domain"]);

        let statistic_domain_index: Vec<(String, i64)> = sqlx::query_as(
            "SELECT name, \"unique\" FROM pragma_index_list('sitestatistic') WHERE name = 'ux_sitestatistic_domain'",
        )
        .fetch_all(database.pool())
        .await
        .expect("sitestatistic index metadata is queryable");
        assert_eq!(
            statistic_domain_index,
            [("ux_sitestatistic_domain".to_owned(), 1)]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&db_path)
                .expect("database file exists")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "database file must be 0600");
            for suffix in ["-wal", "-shm"] {
                let mut path = db_path.as_os_str().to_os_string();
                path.push(suffix);
                let candidate = std::path::PathBuf::from(path);
                if candidate.exists() {
                    let mode = fs::metadata(&candidate)
                        .expect("sidecar exists")
                        .permissions()
                        .mode()
                        & 0o777;
                    assert_eq!(mode, 0o600, "{} must be 0600", candidate.display());
                }
            }
        }

        database
            .health_check()
            .await
            .expect("health check succeeds");
        database.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_database_path_is_rejected() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink-db");
        let target = dir.path().join("target.db");
        fs::write(&target, b"").expect("target file is written");
        let link = dir.path().join("link.db");
        symlink(&target, &link).expect("symlink is created");
        let result = Database::init(&format!("sqlite://{}", link.display()), 1).await;
        assert!(result.is_err(), "symlink database path must be rejected");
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
    async fn phase2_database_upgrades_to_phase3_and_preserves_data() {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

        let dir = temp_dir("upgrade-phase2");
        let db_path = dir.path().join("omnipilot.db");
        let legacy_migrations = temp_dir("upgrade-phase2-migrations");
        let source_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        for file in ["0001_initial.sql", "0002_metadata_cache.sql"] {
            fs::copy(source_dir.join(file), legacy_migrations.path().join(file))
                .expect("legacy migration is copied");
        }

        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("legacy database connects");
        sqlx::migrate::Migrator::new(legacy_migrations.path())
            .await
            .expect("legacy migrator loads")
            .run(&pool)
            .await
            .expect("legacy migrations apply");
        sqlx::query("INSERT INTO \"user\" (name) VALUES ('legacy-user')")
            .execute(&pool)
            .await
            .expect("legacy user is inserted");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .expect("legacy migration versions are queryable");
        assert_eq!(versions, [1, 2]);
        pool.close().await;

        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("phase 3 migration applies");
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(database.pool())
                .await
                .expect("migration versions are queryable");
        assert_eq!(versions, [1, 2, 3]);
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('site', 'sitestatistic') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("phase 3 tables are queryable");
        assert_eq!(tables, ["site", "sitestatistic"]);
        let legacy_users: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM \"user\" WHERE name = 'legacy-user'")
                .fetch_one(database.pool())
                .await
                .expect("legacy data is queryable");
        assert_eq!(legacy_users, 1, "upgrade must preserve existing rows");
        database.close().await;
    }
}
