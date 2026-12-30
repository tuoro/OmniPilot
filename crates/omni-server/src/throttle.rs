use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};

const MAX_FAILURES: u32 = 5;
const BASE_LOCK_SECONDS: u64 = 30;
const MAX_LOCK_SECONDS: u64 = 900;
const ENTRY_TTL: Duration = Duration::from_secs(3_600);
const MAX_ENTRIES: usize = 4_096;
/// 单 IP 全局失败记录的容量上限。
const MAX_IP_ENTRIES: usize = 1_024;
/// 单 IP 跨用户名的固定统计窗口。
const IP_WINDOW: Duration = Duration::from_secs(300);
/// 同一 IP 在窗口内跨大量不同用户名失败达到该阈值后触发 IP 级限流。
const IP_MAX_FAILURES: u32 = 30;
const IP_BASE_LOCK_SECONDS: u64 = 60;
const IP_MAX_LOCK_SECONDS: u64 = 900;
const IP_ENTRY_TTL: Duration = Duration::from_secs(3_600);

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

#[derive(Debug, Clone)]
struct IpFailureRecord {
    failures: u32,
    window_started: Instant,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

#[derive(Debug)]
struct ThrottleState {
    entries: HashMap<ThrottleKey, FailureRecord>,
    ip_entries: HashMap<IpAddr, IpFailureRecord>,
}

/// 进程内有界登录失败限流器。
///
/// 键为经可信代理链解析后的客户端 IP 与 `username.trim().to_lowercase()` 的 SHA-256 摘要（固定长度，
/// 避免超长用户名放大内存）；连续失败 5 次后锁定 30 秒，此后每次失败锁定时长翻倍，
/// 封顶 900 秒。锁定期间由调用方优先返回 429 + `Retry-After`；成功登录清除用户名
/// 失败记录（IP 级洪泛统计独立保留）。条目 1 小时无失败自动过期，最多保留 4096 条，
/// 超出时优先淘汰未锁定/过期条目，绝不优先淘汰正在锁定中的条目。
///
/// 分片锁已移除：所有 `Mutex` 临界区只做内存检查与写回（微秒级），**绝不**跨 DB 查询
/// 或 Argon2 计算持有；并发登录的准入由 Argon2 有界信号量与每 IP 配额共同约束。
#[derive(Debug)]
pub(crate) struct LoginThrottle {
    state: Mutex<ThrottleState>,
}

impl LoginThrottle {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(ThrottleState {
                entries: HashMap::new(),
                ip_entries: HashMap::new(),
            }),
        }
    }

    fn key(ip: IpAddr, username: &str) -> ThrottleKey {
        let normalized = username.trim().to_lowercase();
        let username_hash: [u8; 32] = Sha256::digest(normalized.as_bytes()).into();
        ThrottleKey { ip, username_hash }
    }

    fn prune_entries(entries: &mut HashMap<ThrottleKey, FailureRecord>, now: Instant) {
        entries.retain(|_, record| now.saturating_duration_since(record.last_failure) < ENTRY_TTL);
    }

    fn prune_ip_entries(entries: &mut HashMap<IpAddr, IpFailureRecord>, now: Instant) {
        entries
            .retain(|_, record| now.saturating_duration_since(record.last_failure) < IP_ENTRY_TTL);
    }

    fn evict_entry(entries: &mut HashMap<ThrottleKey, FailureRecord>, now: Instant) {
        let candidate = entries
            .iter()
            .min_by_key(|(_, record)| {
                (
                    record.locked_until.is_some_and(|until| until > now),
                    record.last_failure,
                )
            })
            .map(|(key, _)| key.clone());
        if let Some(key) = candidate {
            entries.remove(&key);
        }
    }

    fn evict_ip_entry(entries: &mut HashMap<IpAddr, IpFailureRecord>, now: Instant) {
        let candidate = entries
            .iter()
            .min_by_key(|(_, record)| {
                (
                    record.locked_until.is_some_and(|until| until > now),
                    record.last_failure,
                )
            })
            .map(|(ip, _)| *ip);
        if let Some(ip) = candidate {
            entries.remove(&ip);
        }
    }

    /// 返回锁定剩余秒数；未锁定时返回 `None`。同时检查用户名与 IP 级锁定。
    pub(crate) fn check(&self, ip: IpAddr, username: &str) -> Option<u64> {
        let now = Instant::now();
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune_entries(&mut state.entries, now);
        Self::prune_ip_entries(&mut state.ip_entries, now);
        let mut remaining: Option<u64> = None;
        if let Some(record) = state.entries.get(&key) {
            if let Some(locked_until) = record.locked_until {
                if locked_until > now {
                    remaining = Some(remaining_seconds(locked_until, now));
                }
            }
        }
        if let Some(record) = state.ip_entries.get(&ip) {
            if let Some(locked_until) = record.locked_until {
                if locked_until > now {
                    let ip_remaining = remaining_seconds(locked_until, now);
                    remaining =
                        Some(remaining.map_or(ip_remaining, |value| value.max(ip_remaining)));
                }
            }
        }
        remaining
    }

    /// 记录一次登录失败；第 5 次失败后开始锁定，响应本身仍为 401。
    pub(crate) fn record_failure(&self, ip: IpAddr, username: &str) {
        let now = Instant::now();
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune_entries(&mut state.entries, now);
        Self::prune_ip_entries(&mut state.ip_entries, now);
        if !state.entries.contains_key(&key) && state.entries.len() >= MAX_ENTRIES {
            Self::evict_entry(&mut state.entries, now);
        }
        let record = state.entries.entry(key).or_insert(FailureRecord {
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

        if !state.ip_entries.contains_key(&ip) && state.ip_entries.len() >= MAX_IP_ENTRIES {
            Self::evict_ip_entry(&mut state.ip_entries, now);
        }
        let ip_record = state.ip_entries.entry(ip).or_insert(IpFailureRecord {
            failures: 0,
            window_started: now,
            last_failure: now,
            locked_until: None,
        });
        if now.saturating_duration_since(ip_record.window_started) >= IP_WINDOW {
            ip_record.failures = 0;
            ip_record.window_started = now;
        }
        ip_record.failures = ip_record.failures.saturating_add(1);
        ip_record.last_failure = now;
        if ip_record.failures >= IP_MAX_FAILURES {
            let exponent = ip_record.failures - IP_MAX_FAILURES;
            let multiplier = 1_u64.checked_shl(exponent.min(16)).unwrap_or(u64::MAX);
            let seconds = IP_BASE_LOCK_SECONDS
                .saturating_mul(multiplier)
                .min(IP_MAX_LOCK_SECONDS);
            ip_record.locked_until = Some(now + Duration::from_secs(seconds));
        }
    }

    /// 成功登录后清除该用户名失败记录；IP 级洪泛统计保持不变。
    pub(crate) fn clear(&self, ip: IpAddr, username: &str) {
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.remove(&key);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }

    #[cfg(test)]
    fn ip_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ip_entries
            .len()
    }

    #[cfg(test)]
    fn has_entry(&self, ip: IpAddr, username: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .contains_key(&Self::key(ip, username))
    }
}

fn remaining_seconds(locked_until: Instant, now: Instant) -> u64 {
    let remaining_ms = locked_until.saturating_duration_since(now).as_millis();
    let seconds = u64::try_from(remaining_ms.div_ceil(1_000)).unwrap_or(1);
    seconds.max(1)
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
    #[test]
    fn full_table_evicts_unlocked_entries_before_locked_ones() {
        use super::MAX_ENTRIES;
        let throttle = LoginThrottle::new();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 0..5 {
            throttle.record_failure(ip, "victim");
        }
        assert!(throttle.check(ip, "victim").is_some());
        for index in 0..(MAX_ENTRIES - 1) {
            throttle.record_failure(ip, &format!("filler-{index}"));
        }
        assert_eq!(throttle.len(), MAX_ENTRIES);
        assert!(
            throttle.has_entry(ip, "victim"),
            "locked entry must survive eviction"
        );
        throttle.record_failure(ip, "overflow");
        assert_eq!(throttle.len(), MAX_ENTRIES);
        assert!(
            throttle.has_entry(ip, "victim"),
            "locked entry must not be evicted first"
        );
    }

    #[test]
    fn ip_wide_failures_lock_only_the_flooding_ip() {
        use super::{IP_MAX_FAILURES, MAX_IP_ENTRIES};
        let throttle = LoginThrottle::new();
        let flooding = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10));
        let legitimate = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20));
        for index in 0..IP_MAX_FAILURES {
            throttle.record_failure(flooding, &format!("spray-{index}"));
        }
        assert!(
            throttle.check(flooding, "brand-new-username").is_some(),
            "ip-wide failure quota should lock the flooding ip"
        );
        assert_eq!(throttle.check(legitimate, "admin"), None);
        for index in 0..(MAX_IP_ENTRIES + 128) {
            let ip = IpAddr::V4(Ipv4Addr::from(
                0x0a00_0000_u32.saturating_add(u32::try_from(index).unwrap_or(0)),
            ));
            throttle.record_failure(ip, "bounded");
        }
        assert!(throttle.ip_len() <= MAX_IP_ENTRIES);
    }
}
