//! 严格有界的负缓存：记录“未找到”与“暂时失败”结论，避免重复打上游。
//!
//! 条目按 FIFO 顺序淘汰，容量固定上限（默认 [`DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES`]）。
//! `NotFound` 类（404 / 空结果）保留 600 秒，`Transient` 类（5xx / 超时 / 限流 /
//! 熔断等）保留 90 秒；过期条目读取时视为未命中并清理。

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// 负缓存默认最大条目数。
pub const DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES: usize = 4096;
/// `NotFound` 类负缓存的 TTL（600 秒）。
pub const NEGATIVE_CACHE_NOT_FOUND_TTL: Duration = Duration::from_secs(600);
/// `Transient` 类负缓存的 TTL（90 秒）。
pub const NEGATIVE_CACHE_TRANSIENT_TTL: Duration = Duration::from_secs(90);

/// 负缓存分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegativeCacheKind {
    /// 未找到（404 / 空结果），TTL 600 秒。
    NotFound,
    /// 暂时失败（5xx / 超时 / 限流 / 熔断等），TTL 90 秒。
    Transient,
}

impl NegativeCacheKind {
    /// 该分类对应的 TTL。
    #[must_use]
    pub const fn ttl(self) -> Duration {
        match self {
            Self::NotFound => NEGATIVE_CACHE_NOT_FOUND_TTL,
            Self::Transient => NEGATIVE_CACHE_TRANSIENT_TTL,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NegativeEntry {
    kind: NegativeCacheKind,
    expires_at: Instant,
}

/// 有界负缓存。
///
/// 容量上限由 `new(max_entries)` 指定；插入新键超过上限时按 FIFO 淘汰最旧的键。
/// `max_entries == 0` 时不保存任何条目。读取过期条目返回 `None` 并移除该条目。
#[derive(Debug)]
pub struct NegativeCache {
    entries: HashMap<String, NegativeEntry>,
    /// 插入顺序（FIFO）；与 `entries` 的键集合保持一致。
    order: VecDeque<String>,
    max_entries: usize,
}

impl NegativeCache {
    /// 创建容量上限为 `max_entries` 的负缓存（`0` 表示不保存任何条目）。
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries,
        }
    }

    /// 读取未过期的负缓存分类；过期条目视为未命中并清理。
    pub fn get(&mut self, key: &str) -> Option<NegativeCacheKind> {
        self.get_at(key, Instant::now())
    }

    /// 按显式时刻读取；过期条目视为未命中并清理。
    pub fn get_at(&mut self, key: &str, now: Instant) -> Option<NegativeCacheKind> {
        let entry = *self.entries.get(key)?;
        if now >= entry.expires_at {
            self.remove(key);
            return None;
        }
        Some(entry.kind)
    }

    /// 以当前时刻写入一个负缓存条目。
    pub fn insert(&mut self, key: impl Into<String>, kind: NegativeCacheKind) {
        self.insert_at(key, kind, Instant::now());
    }

    /// 以显式时刻写入一个负缓存条目；超过容量上限时按 FIFO 淘汰最旧的键。
    ///
    /// 已存在的键只更新分类与过期时刻，不改变它在 FIFO 队列中的位置。
    pub fn insert_at(&mut self, key: impl Into<String>, kind: NegativeCacheKind, now: Instant) {
        if self.max_entries == 0 {
            return;
        }
        let key = key.into();
        let expires_at = now
            .checked_add(kind.ttl())
            .unwrap_or_else(|| now + Duration::from_secs(10 * 365 * 24 * 60 * 60));
        if let Some(entry) = self.entries.get_mut(&key) {
            *entry = NegativeEntry { kind, expires_at };
            return;
        }
        while self.entries.len() >= self.max_entries {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, NegativeEntry { kind, expires_at });
    }

    /// 移除单个键；返回该键是否存在。
    pub fn remove(&mut self, key: &str) -> bool {
        let removed = self.entries.remove(key).is_some();
        if removed {
            self.order.retain(|candidate| candidate != key);
        }
        removed
    }

    /// 清空所有条目。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// 当前条目数（含尚未读取清理的过期条目）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否没有任何条目。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES, NEGATIVE_CACHE_NOT_FOUND_TTL,
        NEGATIVE_CACHE_TRANSIENT_TTL, NegativeCache, NegativeCacheKind,
    };

    #[test]
    fn default_capacity_and_ttl_constants_match_contract() {
        assert_eq!(DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES, 4096);
        assert_eq!(NEGATIVE_CACHE_NOT_FOUND_TTL, Duration::from_secs(600));
        assert_eq!(NEGATIVE_CACHE_TRANSIENT_TTL, Duration::from_secs(90));
        assert_eq!(
            NegativeCacheKind::NotFound.ttl(),
            NEGATIVE_CACHE_NOT_FOUND_TTL
        );
        assert_eq!(
            NegativeCacheKind::Transient.ttl(),
            NEGATIVE_CACHE_TRANSIENT_TTL
        );
    }

    #[test]
    fn capacity_is_bounded_and_evicts_the_oldest_key() {
        let mut cache = NegativeCache::new(3);
        for index in 0..4 {
            cache.insert(format!("key-{index}"), NegativeCacheKind::NotFound);
        }
        assert_eq!(cache.len(), 3);
        assert!(cache.len() <= 3);
        assert_eq!(cache.get("key-0"), None, "oldest key must be evicted");
        for index in 1..4 {
            assert_eq!(
                cache.get(&format!("key-{index}")),
                Some(NegativeCacheKind::NotFound)
            );
        }
    }

    #[test]
    fn default_capacity_stays_bounded_when_overfilled() {
        let mut cache = NegativeCache::new(DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES);
        for index in 0..=DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES {
            cache.insert(format!("key-{index}"), NegativeCacheKind::Transient);
        }
        assert_eq!(cache.len(), DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES);
        assert!(cache.len() <= DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES);
        assert_eq!(cache.get("key-0"), None, "oldest key must be evicted");
        assert_eq!(
            cache.get("key-1"),
            Some(NegativeCacheKind::Transient),
            "the next oldest key survives"
        );
        assert_eq!(
            cache.get(&format!("key-{DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES}")),
            Some(NegativeCacheKind::Transient),
            "the newest key is stored"
        );
    }

    #[test]
    fn not_found_and_transient_entries_expire_at_their_own_ttls() {
        let now = Instant::now();
        let mut cache = NegativeCache::new(8);
        cache.insert_at("missing", NegativeCacheKind::NotFound, now);
        cache.insert_at("down", NegativeCacheKind::Transient, now);

        assert_eq!(
            cache.get_at("missing", now + Duration::from_secs(599)),
            Some(NegativeCacheKind::NotFound)
        );
        assert_eq!(
            cache.get_at("down", now + Duration::from_secs(89)),
            Some(NegativeCacheKind::Transient)
        );

        // 90 秒：Transient 过期并清理，NotFound 仍在。
        assert_eq!(cache.get_at("down", now + Duration::from_secs(90)), None);
        assert_eq!(cache.len(), 1, "expired read must clean the entry");
        assert_eq!(
            cache.get_at("missing", now + Duration::from_secs(599)),
            Some(NegativeCacheKind::NotFound)
        );

        // 600 秒：NotFound 过期。
        assert_eq!(
            cache.get_at("missing", now + Duration::from_secs(600)),
            None
        );
        assert!(cache.is_empty());
    }

    #[test]
    fn remove_clear_and_reinsert_keep_fifo_order_consistent() {
        let mut cache = NegativeCache::new(2);
        cache.insert("a", NegativeCacheKind::NotFound);
        cache.insert("b", NegativeCacheKind::NotFound);
        cache.insert("a", NegativeCacheKind::Transient);
        assert_eq!(
            cache.len(),
            2,
            "updating an existing key must not grow the cache"
        );
        assert_eq!(cache.get("a"), Some(NegativeCacheKind::Transient));

        cache.insert("c", NegativeCacheKind::NotFound);
        assert_eq!(cache.get("a"), None, "oldest key is evicted");
        assert_eq!(cache.get("b"), Some(NegativeCacheKind::NotFound));
        assert_eq!(cache.get("c"), Some(NegativeCacheKind::NotFound));

        assert!(cache.remove("b"));
        assert!(!cache.remove("b"));
        assert_eq!(cache.len(), 1);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        // 清空后重新插入不会因旧 order 残留而误删。
        cache.insert("c", NegativeCacheKind::NotFound);
        cache.insert("d", NegativeCacheKind::NotFound);
        cache.insert("e", NegativeCacheKind::NotFound);
        assert_eq!(cache.get("c"), None);
        assert_eq!(cache.get("d"), Some(NegativeCacheKind::NotFound));
        assert_eq!(cache.get("e"), Some(NegativeCacheKind::NotFound));
    }

    #[test]
    fn zero_capacity_never_stores_entries() {
        let mut cache = NegativeCache::new(0);
        cache.insert("a", NegativeCacheKind::NotFound);
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.get("a"), None);
    }
}
