use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::error::StorageError;

const INITIAL_SCHEMA: &str = include_str!("../migrations/0001_initial.sql");
const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite 连接池与迁移入口。
#[derive(Debug, Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// 打开数据库、执行迁移并返回可用的数据库句柄。
    ///
    /// 每个连接自动设置 WAL、`synchronous = NORMAL`、外键约束、5 秒
    /// `busy_timeout` 与 `create_if_missing(true)`。迁移 SQL 来自
    /// `crates/mp-storage/migrations/`，语句幂等，可在每次启动时安全执行。
    pub async fn init(database_url: &str, max_connections: u32) -> Result<Self, StorageError> {
        let options = SqliteConnectOptions::from_str(database_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY_TIMEOUT);

        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections.max(1))
            .min_connections(0)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await?;

        let database = Self { pool };
        database.run_migrations().await?;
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
        let mut transaction = self.pool.begin().await?;
        sqlx::raw_sql(INITIAL_SCHEMA)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('user', 'systemconfig') ORDER BY name",
        )
        .fetch_all(database.pool())
        .await
        .expect("schema tables are queryable");
        assert_eq!(tables, ["systemconfig", "user"]);

        database
            .health_check()
            .await
            .expect("health check succeeds");
        database.close().await;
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
}
