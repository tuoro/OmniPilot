//! 轻量有界分片限流器：按客户端 IP/Key 约束 MCP 请求速率，内存占用严格有界。

use std::collections::HashMap;
use std::sync::Mutex;

/// 固定分片数，避免单锁热点。
pub const MCP_RATE_LIMIT_SHARDS: usize = 64;
/// 每个分片最多保留的客户端键数量；满载时淘汰最旧桶，内存绝不无界增长。
pub const MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD: usize = 256;
/// 默认桶容量（突发请求数）。
pub const MCP_RATE_LIMIT_CAPACITY: u32 = 120;
/// 默认每秒补充令牌数。
pub const MCP_RATE_LIMIT_REFILL_PER_SEC: u32 = 2;

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: u32,
    last_refill: u64,
}

/// 有界分片令牌桶限流器。
#[derive(Debug)]
pub struct McpRateLimiter {
    shards: Vec<Mutex<HashMap<String, Bucket>>>,
    capacity: u32,
    refill_per_sec: u32,
    max_entries_per_shard: usize,
}

impl Default for McpRateLimiter {
    fn default() -> Self {
        Self::new(MCP_RATE_LIMIT_CAPACITY, MCP_RATE_LIMIT_REFILL_PER_SEC)
    }
}

impl McpRateLimiter {
    /// 使用指定容量与每秒补充速率构造固定 64 分片限流器。
    #[must_use]
    pub fn new(capacity: u32, refill_per_sec: u32) -> Self {
        Self {
            shards: (0..MCP_RATE_LIMIT_SHARDS)
                .map(|_| Mutex::new(HashMap::new()))
                .collect(),
            capacity,
            refill_per_sec,
            max_entries_per_shard: MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD,
        }
    }

    /// 检查一次请求是否被允许；允许时扣减一个令牌。
    pub fn check(&self, key: &str, now: u64) -> bool {
        if self.capacity == 0 {
            return false;
        }
        let index = shard_index(key, self.shards.len());
        let mut map = self
            .shards
            .get(index)
            .expect("shard index in range")
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !map.contains_key(key) && map.len() >= self.max_entries_per_shard {
            // 只允许驱逐按 now 回填后已恢复到满容量（tokens >= capacity，完全空闲）
            // 的旧桶；所有部分回填或耗尽的受限桶都受保护，不能被碰撞 key 驱逐后
            // 重置限流状态。整个分片都受限时 fail-closed 拒绝新桶。
            let oldest = map
                .iter()
                .filter(|(_, bucket)| {
                    let elapsed = now.saturating_sub(bucket.last_refill);
                    let refill = u32::try_from(elapsed)
                        .unwrap_or(u32::MAX)
                        .saturating_mul(self.refill_per_sec);
                    bucket.tokens.saturating_add(refill).min(self.capacity) >= self.capacity
                })
                .min_by_key(|(_, bucket)| bucket.last_refill)
                .map(|(existing, _)| existing.clone());
            if let Some(oldest) = oldest {
                map.remove(&oldest);
            } else {
                // 所有桶都在限流中：fail-closed，拒绝新 key 且不驱逐已有桶。
                return false;
            }
        }
        let entry = map.entry(key.to_owned()).or_insert(Bucket {
            tokens: self.capacity,
            last_refill: now,
        });
        let elapsed = now.saturating_sub(entry.last_refill);
        let refill = u32::try_from(elapsed)
            .unwrap_or(u32::MAX)
            .saturating_mul(self.refill_per_sec);
        entry.tokens = entry.tokens.saturating_add(refill).min(self.capacity);
        entry.last_refill = now;
        if entry.tokens == 0 {
            false
        } else {
            entry.tokens -= 1;
            true
        }
    }

    /// 当前所有分片中的桶总数（仅用于有界性测试与诊断）。
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len()
            })
            .sum()
    }

    /// 分片数量。
    #[must_use]
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }
}

fn shard_index(key: &str, shards: usize) -> usize {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    usize::try_from(hash).unwrap_or(usize::MAX) % shards.max(1)
}

#[cfg(test)]
mod tests {
    use super::McpRateLimiter;

    #[test]
    fn limiter_enforces_capacity_and_refills() {
        let limiter = McpRateLimiter::new(2, 1);
        assert!(limiter.check("ip:1.2.3.4", 10));
        assert!(limiter.check("ip:1.2.3.4", 10));
        assert!(!limiter.check("ip:1.2.3.4", 10));
        assert!(limiter.check("ip:1.2.3.4", 11));
        assert!(!limiter.check("ip:1.2.3.4", 11));
        assert!(limiter.check("ip:1.2.3.5", 10));
    }

    #[test]
    fn limiter_memory_is_strictly_bounded_under_key_flood() {
        let limiter = McpRateLimiter::new(1, 0);
        for index in 0..100_000_u64 {
            let _ = limiter.check(&format!("ip:{index}"), index);
        }
        assert_eq!(limiter.shard_count(), super::MCP_RATE_LIMIT_SHARDS);
        assert!(
            limiter.entry_count()
                <= super::MCP_RATE_LIMIT_SHARDS * super::MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD
        );
        assert!(limiter.entry_count() > 0);
    }
}

#[test]
fn limiter_protects_exhausted_buckets_from_collision_eviction() {
    let limiter = McpRateLimiter::new(1, 0);
    let shards = limiter.shard_count();
    let shard_keys = |limit: usize| {
        (0..)
            .map(|index| format!("ip:10.0.0.{index}"))
            .filter(|key| shard_index(key, shards) == 0)
            .take(limit)
            .collect::<Vec<_>>()
    };
    let keys = shard_keys(super::MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD);
    assert_eq!(keys.len(), super::MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD);
    for key in &keys {
        assert!(limiter.check(key, 10));
    }
    let before = limiter.entry_count();
    let extra = (0..100_000)
        .map(|index| format!("ip:10.0.1.{index}"))
        .find(|key| shard_index(key, shards) == 0 && !keys.iter().any(|existing| existing == key))
        .expect("extra key in shard 0");
    // 该分片全部桶已耗尽：新 key fail-closed，且已有桶不被重置。
    assert!(!limiter.check(&extra, 10));
    assert_eq!(limiter.entry_count(), before);
    assert!(!limiter.check(&keys[0], 10));
}

#[test]
fn limiter_evicts_only_fully_refilled_bucket_when_shard_is_full() {
    let limiter = McpRateLimiter::new(1, 1);
    let shards = limiter.shard_count();
    let keys = (0..)
        .map(|index| format!("ip:10.1.0.{index}"))
        .filter(|key| shard_index(key, shards) == 0)
        .take(super::MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD)
        .collect::<Vec<_>>();
    for key in &keys {
        assert!(limiter.check(key, 10));
    }
    let extra = (0..100_000)
        .map(|index| format!("ip:10.1.1.{index}"))
        .find(|key| shard_index(key, shards) == 0)
        .expect("extra key");
    // 1 秒后回填到 capacity=1，桶已完全空闲，可被驱逐。
    assert!(limiter.check(&extra, 11));
    assert_eq!(
        limiter.entry_count(),
        super::MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD
    );
}

#[test]
fn limiter_protects_partially_refilled_buckets_from_collision_reset() {
    let limiter = McpRateLimiter::new(2, 1);
    let shards = limiter.shard_count();
    let keys = (0..)
        .map(|index| format!("ip:10.2.0.{index}"))
        .filter(|key| shard_index(key, shards) == 0)
        .take(super::MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD)
        .collect::<Vec<_>>();
    for key in &keys {
        assert!(limiter.check(key, 10));
        assert!(limiter.check(key, 10));
    }
    let before = limiter.entry_count();
    let extra = (0..100_000)
        .map(|index| format!("ip:10.2.1.{index}"))
        .find(|key| shard_index(key, shards) == 0 && !keys.iter().any(|existing| existing == key))
        .expect("extra key");
    // 1 秒后仅回填到 1/2，仍是受限桶，不得被驱逐重置。
    assert!(!limiter.check(&extra, 11));
    assert_eq!(limiter.entry_count(), before);
    // 2 秒后恢复到满容量 2，才允许驱逐旧空闲桶。
    assert!(limiter.check(&extra, 12));
    assert_eq!(limiter.entry_count(), before);
}
