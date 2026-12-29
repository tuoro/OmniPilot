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
    /// 数据提供方（`tmdb` / `douban` 等）。
    pub provider: String,
    /// 序列化后的缓存负载。
    pub payload: String,
    /// 过期时间（unix 秒，`expires_at <= now` 即过期）。
    pub expires_at: i64,
    /// 最近一次写入时间（unix 毫秒）。
    pub updated_at: i64,
}

/// 元数据缓存仓储（SQLite 二级缓存）。
///
/// 写入时清理过期行，并把表大小软限制在 `max_entries` 条以内（超出时按
/// `updated_at` 从旧到新淘汰，且本次写入的键不会被自己触发淘汰）。读取到
/// 过期行时按需懒删除并返回 `None`；删除语句带 `expires_at <= now` 条件，
/// 不会误删并发刷新过的行。负载超过 `max_payload_bytes` 时写入被拒绝。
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

    /// 读取未过期的缓存负载与绝对过期时间（unix 秒）。
    ///
    /// 返回 `(payload, expires_at)`，调用方据此计算实际剩余 TTL，避免二级缓存
    /// 回填一级缓存时把剩余寿命延长。命中过期行时按条件删除该行
    /// （`expires_at <= now`）并返回 `None`。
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

    /// 仅当行仍然过期时删除；并发刷新（`expires_at` 变大）后不会误删。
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
            "SELECT cache_key, provider, payload, expires_at, updated_at \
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
        provider: &str,
        payload: &str,
        ttl: Duration,
    ) -> Result<(), StorageError> {
        self.put_with_limit(cache_key, provider, payload, ttl, self.max_entries)
            .await
    }

    /// 写入（或覆盖）缓存条目，并按给定的条目上限做有界淘汰。
    ///
    /// - 负载字节数超过 `max_payload_bytes` 时返回
    ///   [`StorageError::PayloadTooLarge`] 且不写入；
    /// - `max_entries` 至少按 1 生效；
    /// - 过期时间以 unix 秒存储（TTL 向上取整到秒），`updated_at` 以 unix
    ///   毫秒存储；
    /// - 淘汰在清理过期行之后进行，按 `updated_at ASC, cache_key ASC` 选择
    ///   最旧的行，并排除本次写入的 `cache_key`。
    pub async fn put_with_limit(
        &self,
        cache_key: &str,
        provider: &str,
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
        let now_seconds = unix_now_seconds();
        let now_millis = unix_now_millis();
        let expires_at = now_seconds.saturating_add(ttl_seconds(ttl));
        let limit = i64::try_from(max_entries.max(1)).unwrap_or(i64::MAX);

        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO metadata_cache (cache_key, provider, payload, expires_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(cache_key) DO UPDATE SET \
                 provider = excluded.provider, \
                 payload = excluded.payload, \
                 expires_at = excluded.expires_at, \
                 updated_at = excluded.updated_at",
        )
        .bind(cache_key)
        .bind(provider)
        .bind(payload)
        .bind(expires_at)
        .bind(now_millis)
        .execute(&mut *transaction)
        .await?;

        sqlx::query("DELETE FROM metadata_cache WHERE expires_at <= ?1")
            .bind(now_seconds)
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

fn unix_now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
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
    async fn put_get_roundtrip_and_count() {
        let (database, _dir) = test_database("cache-roundtrip").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        assert_eq!(repo.count().await.expect("count is queryable"), 0);
        assert_eq!(repo.get("missing").await.expect("get is queryable"), None);

        repo.put("key", "tmdb", "{\"ok\":true}", Duration::from_secs(60))
            .await
            .expect("put succeeds");

        let (payload, expires_at) = repo
            .get("key")
            .await
            .expect("get is queryable")
            .expect("fresh row exists");
        assert_eq!(payload, "{\"ok\":true}");
        let raw = repo
            .get_raw("key")
            .await
            .expect("get_raw is queryable")
            .expect("raw row exists");
        assert_eq!(raw.cache_key, "key");
        assert_eq!(raw.provider, "tmdb");
        assert_eq!(raw.payload, "{\"ok\":true}");
        assert_eq!(expires_at, raw.expires_at);
        let now_seconds = unix_now_seconds();
        assert!(raw.expires_at > now_seconds, "expires_at is unix seconds");
        assert!(
            raw.updated_at >= now_seconds.saturating_mul(1000),
            "updated_at is unix milliseconds"
        );
        assert_eq!(repo.count().await.expect("count is queryable"), 1);
    }

    #[tokio::test]
    async fn put_upserts_existing_key() {
        let (database, _dir) = test_database("cache-upsert").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("key", "tmdb", "first", Duration::from_secs(60))
            .await
            .expect("first put succeeds");
        repo.put("key", "douban", "second", Duration::from_secs(120))
            .await
            .expect("second put succeeds");

        assert_eq!(repo.count().await.expect("count is queryable"), 1);
        let raw = repo
            .get_raw("key")
            .await
            .expect("get_raw is queryable")
            .expect("raw row exists");
        assert_eq!(raw.provider, "douban");
        assert_eq!(raw.payload, "second");
        assert_eq!(
            repo.get("key")
                .await
                .expect("get is queryable")
                .map(|(payload, _)| payload),
            Some("second".to_owned())
        );
    }

    #[tokio::test]
    async fn expired_rows_are_lazily_deleted() {
        let (database, _dir) = test_database("cache-expiry").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("key", "tmdb", "payload", Duration::from_secs(60))
            .await
            .expect("put succeeds");
        sqlx::query("UPDATE metadata_cache SET expires_at = 0 WHERE cache_key = 'key'")
            .execute(database.pool())
            .await
            .expect("row is expired manually");

        // 原始行仍然存在，且未过期的 get 会懒删除并返回 None。
        assert!(
            repo.get_raw("key")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );
        assert_eq!(repo.get("key").await.expect("get is queryable"), None);
        assert!(
            repo.get_raw("key")
                .await
                .expect("get_raw is queryable")
                .is_none()
        );
        assert_eq!(repo.count().await.expect("count is queryable"), 0);
    }

    #[tokio::test]
    async fn stale_get_does_not_delete_refreshed_row() {
        let (database, _dir) = test_database("cache-stale-get").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("key", "tmdb", "payload", Duration::from_secs(60))
            .await
            .expect("put succeeds");
        let stale_now = unix_now_seconds();

        // 模拟 TOCTOU：读取时行已过期，但在条件删除前被并发刷新。
        sqlx::query("UPDATE metadata_cache SET expires_at = 0 WHERE cache_key = 'key'")
            .execute(database.pool())
            .await
            .expect("row is expired manually");
        sqlx::query("UPDATE metadata_cache SET expires_at = ?1 WHERE cache_key = 'key'")
            .bind(stale_now.saturating_add(120))
            .execute(database.pool())
            .await
            .expect("row is refreshed concurrently");

        let deleted = repo
            .delete_if_expired("key", stale_now)
            .await
            .expect("conditional delete is queryable");
        assert_eq!(deleted, 0, "stale get must not delete the refreshed row");
        assert!(
            repo.get_raw("key")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );
        assert_eq!(
            repo.get("key")
                .await
                .expect("get is queryable")
                .map(|(payload, _)| payload),
            Some("payload".to_owned())
        );

        // 真正过期时条件删除生效。
        sqlx::query("UPDATE metadata_cache SET expires_at = 0 WHERE cache_key = 'key'")
            .execute(database.pool())
            .await
            .expect("row is expired again");
        assert_eq!(repo.get("key").await.expect("get is queryable"), None);
        assert_eq!(repo.count().await.expect("count is queryable"), 0);
    }

    #[tokio::test]
    async fn purge_expired_only_removes_expired_rows() {
        let (database, _dir) = test_database("cache-purge").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("stale", "tmdb", "old", Duration::from_secs(60))
            .await
            .expect("stale put succeeds");
        repo.put("fresh", "tmdb", "new", Duration::from_secs(60))
            .await
            .expect("fresh put succeeds");
        sqlx::query("UPDATE metadata_cache SET expires_at = 1 WHERE cache_key = 'stale'")
            .execute(database.pool())
            .await
            .expect("stale row is expired manually");

        assert_eq!(
            repo.purge_expired().await.expect("purge succeeds"),
            1,
            "only the expired row is deleted"
        );
        assert_eq!(repo.count().await.expect("count is queryable"), 1);
        assert_eq!(repo.get("stale").await.expect("get is queryable"), None);
        assert_eq!(
            repo.get("fresh")
                .await
                .expect("get is queryable")
                .map(|(payload, _)| payload),
            Some("new".to_owned())
        );
        assert_eq!(repo.purge_expired().await.expect("purge succeeds"), 0);
    }

    #[tokio::test]
    async fn put_with_limit_evicts_oldest_rows() {
        let (database, _dir) = test_database("cache-limit").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        assert_eq!(DEFAULT_METADATA_CACHE_MAX_ENTRIES, 4096);

        repo.put_with_limit("a", "tmdb", "1", Duration::from_secs(60), 2)
            .await
            .expect("put a succeeds");
        sqlx::query("UPDATE metadata_cache SET updated_at = 1 WHERE cache_key = 'a'")
            .execute(database.pool())
            .await
            .expect("a timestamp is set");
        repo.put_with_limit("b", "tmdb", "2", Duration::from_secs(60), 2)
            .await
            .expect("put b succeeds");
        sqlx::query("UPDATE metadata_cache SET updated_at = 2 WHERE cache_key = 'b'")
            .execute(database.pool())
            .await
            .expect("b timestamp is set");

        repo.put_with_limit("c", "tmdb", "3", Duration::from_secs(60), 2)
            .await
            .expect("put c succeeds");
        sqlx::query("UPDATE metadata_cache SET updated_at = 3 WHERE cache_key = 'c'")
            .execute(database.pool())
            .await
            .expect("c timestamp is set");

        assert_eq!(repo.count().await.expect("count is queryable"), 2);
        assert!(
            repo.get_raw("a")
                .await
                .expect("get_raw is queryable")
                .is_none(),
            "oldest row a must be evicted"
        );
        assert!(
            repo.get_raw("b")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );
        assert!(
            repo.get_raw("c")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );

        // 重写 b 会刷新其 updated_at；随后新增 d 触发淘汰时，最旧的 c 被移除。
        repo.put_with_limit("b", "tmdb", "2b", Duration::from_secs(60), 2)
            .await
            .expect("put b again succeeds");
        repo.put_with_limit("d", "tmdb", "4", Duration::from_secs(60), 2)
            .await
            .expect("put d succeeds");
        assert_eq!(repo.count().await.expect("count is queryable"), 2);
        assert!(
            repo.get_raw("b")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );
        assert!(
            repo.get_raw("c")
                .await
                .expect("get_raw is queryable")
                .is_none(),
            "c must be evicted after b was refreshed"
        );
        assert!(
            repo.get_raw("d")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );
    }

    #[tokio::test]
    async fn fresh_key_is_not_evicted_by_its_own_write() {
        let (database, _dir) = test_database("cache-fresh-key").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put_with_limit("a", "tmdb", "1", Duration::from_secs(60), 10)
            .await
            .expect("put a succeeds");
        repo.put_with_limit("b", "tmdb", "2", Duration::from_secs(60), 10)
            .await
            .expect("put b succeeds");
        // 让既有行的 updated_at 远大于当前时间，使新写入的行成为“最旧”候选，
        // 从而验证淘汰显式排除了本次写入的键。
        sqlx::query(
            "UPDATE metadata_cache SET updated_at = 9000000000000 WHERE cache_key IN ('a', 'b')",
        )
        .execute(database.pool())
        .await
        .expect("existing timestamps are moved to the future");

        repo.put_with_limit("current", "tmdb", "3", Duration::from_secs(60), 2)
            .await
            .expect("put current succeeds");

        assert_eq!(repo.count().await.expect("count is queryable"), 2);
        assert!(
            repo.get_raw("current")
                .await
                .expect("get_raw is queryable")
                .is_some(),
            "the key being written must not be evicted by its own write"
        );
        assert!(
            repo.get_raw("a")
                .await
                .expect("get_raw is queryable")
                .is_none(),
            "oldest other row is evicted"
        );
        assert!(
            repo.get_raw("b")
                .await
                .expect("get_raw is queryable")
                .is_some()
        );
    }

    #[tokio::test]
    async fn oversized_payload_is_rejected_and_not_stored() {
        let (database, _dir) = test_database("cache-oversize").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        let oversized = "x".repeat(DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES + 1);

        let error = repo
            .put("big", "tmdb", &oversized, Duration::from_secs(60))
            .await
            .expect_err("oversized payload is rejected");
        assert!(
            matches!(
                error,
                StorageError::PayloadTooLarge { limit, actual }
                    if limit == DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES
                        && actual == DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES + 1
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(repo.count().await.expect("count is queryable"), 0);

        let error = repo
            .put_with_limit("big2", "tmdb", &oversized, Duration::from_secs(60), 10)
            .await
            .expect_err("oversized payload is rejected by put_with_limit too");
        assert!(matches!(error, StorageError::PayloadTooLarge { .. }));
        assert_eq!(repo.count().await.expect("count is queryable"), 0);

        let at_limit = "y".repeat(DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES);
        repo.put("ok", "tmdb", &at_limit, Duration::from_secs(60))
            .await
            .expect("payload at the limit is accepted");
        assert_eq!(repo.count().await.expect("count is queryable"), 1);
    }

    #[tokio::test]
    async fn zero_ttl_is_not_retained() {
        let (database, _dir) = test_database("cache-zero-ttl").await;
        let repo = MetadataCacheRepo::new(database.pool().clone());
        repo.put("key", "tmdb", "payload", Duration::ZERO)
            .await
            .expect("put succeeds");
        assert_eq!(repo.get("key").await.expect("get is queryable"), None);
        assert_eq!(repo.count().await.expect("count is queryable"), 0);
    }
}
