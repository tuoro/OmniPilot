use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

const MAX_FAILURES: u32 = 5;
const BASE_LOCK_SECONDS: u64 = 30;
const MAX_LOCK_SECONDS: u64 = 900;
const ENTRY_TTL: Duration = Duration::from_secs(3_600);
const MAX_ENTRIES: usize = 4_096;
const ATTEMPT_LOCK_SHARDS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ThrottleKey {
    ip: IpAddr,
    username_hash: [u8; 32],
}

#[derive(Debug, Clone)]
struct FailureRecord {
    failures: u32,
    locked_until: Option<Instant>,
    last_failure: Instant,
}

/// 进程内有界登录失败限流器。
///
/// 键为直连客户端 IP 与 `username.trim().to_lowercase()` 的 SHA-256 摘要（固定
/// 长度，避免超长用户名放大内存）；连续失败 5 次后锁定 30 秒，此后每次失败锁定时长
/// 翻倍，封顶 900 秒。锁定期间由调用方优先返回 429 + `Retry-After`；成功登录
/// 清除记录。条目 1 小时无失败自动过期，最多保留 4096 条，超出时淘汰最久未失败
/// 的条目。登录处理器在 `lock_attempt` 分片锁内完成“检查→校验→记录/清除”，
/// 防止并发请求同时越过检查点。
#[derive(Debug)]
pub(crate) struct LoginThrottle {
    entries: Mutex<HashMap<ThrottleKey, FailureRecord>>,
    attempt_locks: Vec<Arc<AsyncMutex<()>>>,
}

impl LoginThrottle {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            attempt_locks: (0..ATTEMPT_LOCK_SHARDS)
                .map(|_| Arc::new(AsyncMutex::new(())))
                .collect(),
        }
    }

    /// 获取与 `(ip, normalized username)` 绑定的分片异步锁，串行化同一登录键的
    /// 检查、密码校验与失败记录/清除，关闭并发绕过锁定窗口。
    pub(crate) async fn lock_attempt(&self, ip: IpAddr, username: &str) -> OwnedMutexGuard<()> {
        let key = Self::key(ip, username);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        let shard = usize::try_from(hasher.finish()).unwrap_or(0) % ATTEMPT_LOCK_SHARDS;
        self.attempt_locks[shard].clone().lock_owned().await
    }

    fn key(ip: IpAddr, username: &str) -> ThrottleKey {
        let normalized = username.trim().to_lowercase();
        let username_hash: [u8; 32] = Sha256::digest(normalized.as_bytes()).into();
        ThrottleKey { ip, username_hash }
    }

    fn prune(entries: &mut HashMap<ThrottleKey, FailureRecord>, now: Instant) {
        entries.retain(|_, record| now.saturating_duration_since(record.last_failure) < ENTRY_TTL);
    }

    /// 返回锁定剩余秒数；未锁定时返回 `None`。
    pub(crate) fn check(&self, ip: IpAddr, username: &str) -> Option<u64> {
        let now = Instant::now();
        let key = Self::key(ip, username);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune(&mut entries, now);
        let record = entries.get(&key)?;
        let locked_until = record.locked_until?;
        if locked_until <= now {
            return None;
        }
        let remaining_ms = locked_until.saturating_duration_since(now).as_millis();
        let seconds = u64::try_from(remaining_ms.div_ceil(1_000)).unwrap_or(1);
        Some(seconds.max(1))
    }

    /// 记录一次登录失败；第 5 次失败后开始锁定，响应本身仍为 401。
    pub(crate) fn record_failure(&self, ip: IpAddr, username: &str) {
        let now = Instant::now();
        let key = Self::key(ip, username);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune(&mut entries, now);
        if !entries.contains_key(&key) && entries.len() >= MAX_ENTRIES {
            if let Some(oldest_key) = entries
                .iter()
                .min_by_key(|(_, record)| record.last_failure)
                .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest_key);
            }
        }
        let record = entries.entry(key).or_insert(FailureRecord {
            failures: 0,
            locked_until: None,
            last_failure: now,
        });
        record.failures = record.failures.saturating_add(1);
        record.last_failure = now;
        if record.failures >= MAX_FAILURES {
            let seconds = lock_seconds_for_failures(record.failures);
            record.locked_until = Some(now + Duration::from_secs(seconds));
        }
    }

    /// 成功登录后清除失败记录。
    pub(crate) fn clear(&self, ip: IpAddr, username: &str) {
        let key = Self::key(ip, username);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.remove(&key);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

fn lock_seconds_for_failures(failures: u32) -> u64 {
    if failures < MAX_FAILURES {
        return 0;
    }
    let exponent = failures - MAX_FAILURES;
    let multiplier = 1_u64.checked_shl(exponent.min(16)).unwrap_or(u64::MAX);
    BASE_LOCK_SECONDS
        .saturating_mul(multiplier)
        .min(MAX_LOCK_SECONDS)
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::{LoginThrottle, MAX_ENTRIES};

    #[test]
    fn fifth_failure_locks_and_backoff_doubles_to_cap() {
        let throttle = LoginThrottle::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 0..4 {
            assert_eq!(throttle.check(ip, "Alice"), None);
            throttle.record_failure(ip, "Alice");
        }
        assert_eq_none(throttle.check(ip, " alice "));
        throttle.record_failure(ip, " alice ");
        let retry = throttle
            .check(ip, "ALICE")
            .expect("locked after 5 failures");
        assert!((29..=30).contains(&retry), "retry={retry}");
    }

    #[test]
    fn successful_login_clears_failures() {
        let throttle = LoginThrottle::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 0..5 {
            throttle.record_failure(ip, "alice");
        }
        assert!(throttle.check(ip, "alice").is_some());
        throttle.clear(ip, "alice");
        assert_eq!(throttle.check(ip, "alice"), None);
    }

    #[test]
    fn lock_duration_doubles_from_30_and_caps_at_900() {
        use super::lock_seconds_for_failures;
        assert_eq!(lock_seconds_for_failures(4), 0);
        assert_eq!(lock_seconds_for_failures(5), 30);
        assert_eq!(lock_seconds_for_failures(6), 60);
        assert_eq!(lock_seconds_for_failures(7), 120);
        assert_eq!(lock_seconds_for_failures(8), 240);
        assert_eq!(lock_seconds_for_failures(9), 480);
        assert_eq!(lock_seconds_for_failures(10), 900);
        assert_eq!(lock_seconds_for_failures(20), 900);
        assert_eq!(lock_seconds_for_failures(u32::MAX), 900);
    }

    #[test]
    fn huge_usernames_do_not_grow_throttle_keys() {
        let throttle = LoginThrottle::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let huge = "a".repeat(1_000_000);
        throttle.record_failure(ip, &huge);
        assert_eq!(throttle.len(), 1);
        assert!(std::mem::size_of::<super::ThrottleKey>() <= 64);
    }

    #[test]
    fn entries_are_bounded() {
        let throttle = LoginThrottle::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for index in 0..(MAX_ENTRIES + 128) {
            throttle.record_failure(ip, &format!("user-{index}"));
        }
        assert!(throttle.len() <= MAX_ENTRIES);
    }

    fn assert_eq_none(value: Option<u64>) {
        assert_eq!(value, None);
    }
}
