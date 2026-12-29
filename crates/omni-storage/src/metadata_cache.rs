use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;

use crate::error::StorageError;

/// 元数据缓存默认最多保留的条目数。
pub const DEFAULT_METADATA_CACHE_MAX_ENTRIES: usize = 4096;
/// 单条缓存负载默认允许的最大字节数（512 KiB）。
pub const DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES: usize = 512 * 1024;

/// 元数据缓存表的一行原始记录（包含已过期但尚未清理的行）。
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct CacheEntry {
    /// 缓存键。
    pub cache_key: String,
    /// 序列化后的缓存负载。
    pub payload: String,
    /// 过期时间（Unix 秒，`expires_at <= now` 即过期）。
    pub expires_at: i64,
    /// 最近一次写入时间（Unix 秒）。
    pub updated_at: i64,
}

/// 元数据缓存仓储（SQLite 二级缓存）。
///
/// 写入时清理过期行，并把表大小软限制在 `max_entries` 条以内（超出时按
/// `updated_at` 从旧到新淘汰，且本次写入的键不会被自己触发淘汰）。读取到
/// 过期行时按需懒删除并返回 `None`。所有时间戳统一为 Unix 秒。
#[derive(Debug, Clone)]
pub struct MetadataCacheRepo {
    pool: SqlitePool,
    max_entries: usize,
    max_payload_bytes: usize,
}

impl MetadataCacheRepo {
    /// 使用默认上限（4096 条、单条 512 KiB）创建缓存仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            max_entries: DEFAULT_METADATA_CACHE_MAX_ENTRIES,
            max_payload_bytes: DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
        }
    }

    /// 使用自定义条目上限创建缓存仓储（负载上限仍为默认值）。
    #[must_use]
    pub fn with_max_entries(pool: SqlitePool, max_entries: usize) -> Self {
        Self {
            pool,
            max_entries,
            max_payload_bytes: DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
        }
    }

    /// 使用自定义条目上限与单条负载上限创建缓存仓储。
    #[must_use]
    pub fn with_limits(pool: SqlitePool, max_entries: usize, max_payload_bytes: usize) -> Self {
        Self {
            pool,
            max_entries,
            max_payload_bytes,
        }
    }

    /// 读取未过期的缓存负载与绝对过期时间（Unix 秒）。
    pub async fn get(&self, cache_key: &str) -> Result<Option<(String, i64)>, StorageError> {
        let now = unix_now_seconds();
        let row: Option<(String, i64)> =
            sqlx::query_as("SELECT payload, expires_at FROM metadata_cache WHERE cache_key = ?1")
                .bind(cache_key)
                .fetch_optional(&self.pool)
                .await?;
        match row {
            Some((payload, expires_at)) if expires_at > now => Ok(Some((payload, expires_at))),
            Some(_) => {
                self.delete_if_expired(cache_key, now).await?;
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn delete_if_expired(
        &self,
        cache_key: &str,
        now_seconds: i64,
    ) -> Result<u64, StorageError> {
        let result =
            sqlx::query("DELETE FROM metadata_cache WHERE cache_key = ?1 AND expires_at <= ?2")
                .bind(cache_key)
                .bind(now_seconds)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected())
    }

    /// 读取原始行（不判断是否过期，也不删除），供测试与诊断使用。
    pub async fn get_raw(&self, cache_key: &str) -> Result<Option<CacheEntry>, StorageError> {
        let entry = sqlx::query_as::<_, CacheEntry>(
            "SELECT cache_key, payload, expires_at, updated_at \
             FROM metadata_cache WHERE cache_key = ?1",
        )
        .bind(cache_key)
        .fetch_optional(&self.pool)
        .await?;
        Ok(entry)
    }

    /// 写入（或覆盖）缓存条目，并按默认上限做有界淘汰。
    pub async fn put(
        &self,
        cache_key: &str,
        payload: &str,
        ttl: Duration,
    ) -> Result<(), StorageError> {
        self.put_with_limit(cache_key, payload, ttl, self.max_entries)
            .await
    }

    /// 写入（或覆盖）缓存条目，并按给定的条目上限做有界淘汰。
    pub async fn put_with_limit(
        &self,
        cache_key: &str,
        payload: &str,
        ttl: Duration,
        max_entries: usize,
    ) -> Result<(), StorageError> {
        let actual = payload.len();
        if actual > self.max_payload_bytes {
            return Err(StorageError::PayloadTooLarge {
                limit: self.max_payload_bytes,
                actual,
            });
        }
        let now = unix_now_seconds();
        let expires_at = now.saturating_add(ttl_seconds(ttl));
        let limit = i64::try_from(max_entries.max(1)).unwrap_or(i64::MAX);

        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO metadata_cache (cache_key, payload, expires_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(cache_key) DO UPDATE SET \
                 payload = excluded.payload, \
                 expires_at = excluded.expires_at, \
                 updated_at = excluded.updated_at",
        )
        .bind(cache_key)
        .bind(payload)
        .bind(expires_at)
        .bind(now)
        .execute(&mut *transaction)
        .await?;

        sqlx::query("DELETE FROM metadata_cache WHERE expires_at <= ?1")
            .bind(now)
            .execute(&mut *transaction)
            .await?;

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata_cache")
            .fetch_one(&mut *transaction)
            .await?;
        let excess = count.saturating_sub(limit);
        if excess > 0 {
            sqlx::query(
                "DELETE FROM metadata_cache WHERE cache_key <> ?1 AND cache_key IN ( \
                     SELECT cache_key FROM metadata_cache WHERE cache_key <> ?1 \
                     ORDER BY updated_at ASC, cache_key ASC LIMIT ?2 \
                 )",
            )
            .bind(cache_key)
            .bind(excess)
            .execute(&mut *transaction)
            .await?;
        }

        transaction.commit().await?;
        Ok(())
    }

    /// 删除所有已过期行，返回删除的行数。
    pub async fn purge_expired(&self) -> Result<u64, StorageError> {
        let now = unix_now_seconds();
        let result = sqlx::query("DELETE FROM metadata_cache WHERE expires_at <= ?1")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// 返回表中当前行数（含尚未清理的过期行）。
    pub async fn count(&self) -> Result<u64, StorageError> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata_cache")
            .fetch_one(&self.pool)
            .await?;
        Ok(u64::try_from(count).unwrap_or(0))
    }
}

fn unix_now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn ttl_seconds(ttl: Duration) -> i64 {
    let seconds = ttl
        .as_secs()
        .saturating_add(u64::from(ttl.subsec_nanos() > 0));
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        DEFAULT_METADATA_CACHE_MAX_ENTRIES, DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
        MetadataCacheRepo, unix_now_seconds,
    };
    use crate::error::StorageError;
    use crate::test_support::test_database;

    #[tokio::test]
    async fn put_get_roundtrip_and_unix_seconds() {
        let (database, _dir) = test_database("cache-roundtrip").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        assert_eq!(repo.count().await.expect("count"), 0);
        assert_eq!(repo.get("missing").await.expect("get"), None);
        repo.put("key", "{\"ok\":true}", Duration::from_secs(60))
            .await
            .expect("put");
        let (payload, expires_at) = repo.get("key").await.expect("get").expect("fresh");
        assert_eq!(payload, "{\"ok\":true}");
        let raw = repo.get_raw("key").await.expect("raw").expect("raw row");
        assert_eq!(raw.cache_key, "key");
        assert_eq!(expires_at, raw.expires_at);
        let now = unix_now_seconds();
        assert!(raw.expires_at > now);
        assert!(
            (raw.updated_at - now).abs() <= 1,
            "updated_at is Unix seconds"
        );
        assert_eq!(repo.count().await.expect("count"), 1);
        database.close().await;
    }

    #[tokio::test]
    async fn upsert_and_expiry_are_bounded_and_conditional() {
        let (database, _dir) = test_database("cache-expiry").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("key", "first", Duration::from_secs(60))
            .await
            .expect("put");
        repo.put("key", "second", Duration::from_secs(120))
            .await
            .expect("upsert");
        assert_eq!(repo.count().await.expect("count"), 1);
        assert_eq!(
            repo.get("key")
                .await
                .expect("get")
                .map(|(payload, _)| payload),
            Some("second".to_owned())
        );
        let stale_now = unix_now_seconds();
        sqlx::query("UPDATE metadata_cache SET expires_at = 0 WHERE cache_key = 'key'")
            .execute(database.pool())
            .await
            .expect("expire");
        sqlx::query("UPDATE metadata_cache SET expires_at = ?1 WHERE cache_key = 'key'")
            .bind(stale_now + 120)
            .execute(database.pool())
            .await
            .expect("refresh");
        assert_eq!(
            repo.delete_if_expired("key", stale_now)
                .await
                .expect("delete"),
            0
        );
        assert!(repo.get("key").await.expect("get").is_some());
        sqlx::query("UPDATE metadata_cache SET expires_at = 0 WHERE cache_key = 'key'")
            .execute(database.pool())
            .await
            .expect("expire again");
        assert_eq!(repo.get("key").await.expect("get"), None);
        assert_eq!(repo.count().await.expect("count"), 0);
        database.close().await;
    }

    #[tokio::test]
    async fn eviction_keeps_fresh_write_and_rejects_oversized_payload() {
        let (database, _dir) = test_database("cache-limit").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        assert_eq!(DEFAULT_METADATA_CACHE_MAX_ENTRIES, 4096);
        repo.put_with_limit("a", "1", Duration::from_secs(60), 2)
            .await
            .expect("a");
        sqlx::query("UPDATE metadata_cache SET updated_at = 1 WHERE cache_key = 'a'")
            .execute(database.pool())
            .await
            .expect("a timestamp");
        repo.put_with_limit("b", "2", Duration::from_secs(60), 2)
            .await
            .expect("b");
        sqlx::query("UPDATE metadata_cache SET updated_at = 2 WHERE cache_key = 'b'")
            .execute(database.pool())
            .await
            .expect("b timestamp");
        repo.put_with_limit("c", "3", Duration::from_secs(60), 2)
            .await
            .expect("c");
        assert_eq!(repo.count().await.expect("count"), 2);
        assert!(repo.get_raw("a").await.expect("raw").is_none());
        assert!(repo.get_raw("b").await.expect("raw").is_some());
        assert!(repo.get_raw("c").await.expect("raw").is_some());

        let oversized = "x".repeat(DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES + 1);
        let error = repo
            .put("big", &oversized, Duration::from_secs(60))
            .await
            .expect_err("oversized");
        assert!(matches!(
            error,
            StorageError::PayloadTooLarge { limit, actual }
                if limit == DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES
                    && actual == DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES + 1
        ));
        database.close().await;
    }

    #[tokio::test]
    async fn zero_ttl_is_not_retained_and_purge_removes_expired() {
        let (database, _dir) = test_database("cache-zero").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("zero", "payload", Duration::ZERO)
            .await
            .expect("put");
        assert_eq!(repo.get("zero").await.expect("get"), None);
        repo.put("stale", "old", Duration::from_secs(60))
            .await
            .expect("stale");
        repo.put("fresh", "new", Duration::from_secs(60))
            .await
            .expect("fresh");
        sqlx::query("UPDATE metadata_cache SET expires_at = 1 WHERE cache_key = 'stale'")
            .execute(database.pool())
            .await
            .expect("expire");
        assert_eq!(repo.purge_expired().await.expect("purge"), 1);
        assert_eq!(repo.count().await.expect("count"), 1);
        database.close().await;
    }
}
