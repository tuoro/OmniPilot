use std::time::Duration;

use moka::future::Cache;

/// 基于 `moka::future::Cache` 的有界缓存封装。
///
/// 统一通过 `max_capacity` 与 `time_to_live` 构造，从机制上限制内存占用。
pub struct BoundedCache<K, V> {
    inner: Cache<K, V>,
}

impl<K, V> Clone for BoundedCache<K, V> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<K, V> BoundedCache<K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// 创建具有最大容量与条目存活时间的缓存。
    #[must_use]
    pub fn new(max_capacity: u64, time_to_live: Duration) -> Self {
        Self {
            inner: Cache::builder()
                .max_capacity(max_capacity)
                .time_to_live(time_to_live)
                .build(),
        }
    }

    /// 读取缓存值。
    pub async fn get(&self, key: &K) -> Option<V> {
        self.inner.get(key).await
    }

    /// 写入缓存值，超出容量时由 `moka` 按策略淘汰。
    pub async fn insert(&self, key: K, value: V) {
        self.inner.insert(key, value).await;
    }

    /// 使指定键失效。
    pub async fn invalidate(&self, key: &K) {
        self.inner.invalidate(key).await;
    }

    /// 清空全部缓存条目并等待维护任务完成。
    pub async fn invalidate_all(&self) {
        self.inner.invalidate_all();
        self.inner.run_pending_tasks().await;
    }

    /// 返回当前条目数（先运行待处理的维护任务）。
    pub async fn len(&self) -> u64 {
        self.inner.run_pending_tasks().await;
        self.inner.entry_count()
    }

    /// 判断缓存是否为空。
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::BoundedCache;

    #[tokio::test]
    async fn capacity_bounds_retained_entries() {
        let cache: BoundedCache<String, u64> = BoundedCache::new(2, Duration::from_secs(60));
        for value in 0..20_u64 {
            cache.insert(format!("key-{value}"), value).await;
        }
        let retained = cache.len().await;
        assert!(
            retained <= 2,
            "cache retained {retained} entries beyond capacity"
        );
        assert!(!cache.is_empty().await);
    }

    #[tokio::test]
    async fn entries_expire_after_time_to_live() {
        let cache: BoundedCache<String, u64> = BoundedCache::new(8, Duration::from_millis(40));
        cache.insert("ephemeral".to_owned(), 7).await;
        assert_eq!(cache.get(&"ephemeral".to_owned()).await, Some(7));
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(cache.get(&"ephemeral".to_owned()).await, None);
    }

    #[tokio::test]
    async fn invalidate_removes_single_key_and_all_entries() {
        let cache: BoundedCache<String, u64> = BoundedCache::new(8, Duration::from_secs(60));
        cache.insert("a".to_owned(), 1).await;
        cache.insert("b".to_owned(), 2).await;
        cache.invalidate(&"a".to_owned()).await;
        assert_eq!(cache.get(&"a".to_owned()).await, None);
        assert_eq!(cache.get(&"b".to_owned()).await, Some(2));

        cache.invalidate_all().await;
        assert!(cache.is_empty().await);
    }
}
