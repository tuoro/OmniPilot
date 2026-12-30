//! 进程内有界登录失败限流器与 RAII 尝试守卫。
//!
//! 键为经可信代理链解析后的客户端 IP 与 `username.trim().to_lowercase()` 的 SHA-256
//! 摘要（固定长度，避免超长用户名放大内存）；连续失败 5 次后锁定 30 秒，此后每次
//! 失败锁定时长翻倍，封顶 900 秒。锁定过期后立即清零失败计数，避免短锁被误当成
//! 永久锁。并发尝试在进入密码校验前预留名额，由 [`AttemptGuard`] 的 Drop 在调用方
//! 提前退出（例如客户端断开）时自动释放。

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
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
    /// 已通过 `begin_attempt` 预留、尚未得出成功/失败结论的并发尝试数。
    in_flight: u32,
    locked_until: Option<Instant>,
    last_failure: Instant,
}

#[derive(Debug, Clone)]
struct IpFailureRecord {
    failures: u32,
    /// 该 IP 上已预留、尚未结算的并发登录尝试数。
    in_flight: u32,
    window_started: Instant,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

#[derive(Debug)]
struct ThrottleState {
    entries: HashMap<ThrottleKey, FailureRecord>,
    ip_entries: HashMap<IpAddr, IpFailureRecord>,
}

#[derive(Debug, Clone)]
enum Clock {
    Real,
    #[cfg(test)]
    Manual(Arc<Mutex<Instant>>),
}

impl Clock {
    fn now(&self) -> Instant {
        match self {
            Self::Real => Instant::now(),
            #[cfg(test)]
            Self::Manual(now) => *now
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }
}

/// 进程内有界登录失败限流器。
///
/// 所有 `Mutex` 临界区只做内存检查与写回（微秒级），**绝不**跨 DB 查询或 Argon2
/// 计算持有；并发登录的准入由 Argon2 有界信号量与每 IP 配额共同约束。
#[derive(Debug)]
pub struct LoginThrottle {
    state: Mutex<ThrottleState>,
    clock: Clock,
}

/// 一次已预留登录尝试的 RAII 守卫。
///
/// 调用方必须用 [`AttemptGuard::record_failure`]（失败）或 [`AttemptGuard::clear`]
/// （成功）结算；若守卫在未结算的情况下被丢弃（例如客户端断开、future 被取消），
/// `Drop` 会自动释放预留名额，不会把用户名/IP 的并发额度永久占满。
#[derive(Debug)]
pub struct AttemptGuard {
    throttle: Arc<LoginThrottle>,
    ip: IpAddr,
    username: String,
    settled: bool,
}

impl AttemptGuard {
    /// 记录本次登录失败并结算预留（第 5 次失败后开始锁定）。
    pub fn record_failure(mut self) {
        self.settled = true;
        let throttle = Arc::clone(&self.throttle);
        let ip = self.ip;
        let username = std::mem::take(&mut self.username);
        throttle.record_failure(ip, &username);
    }

    /// 记录本次登录成功（清除用户名失败记录）并结算预留。
    pub fn clear(mut self) {
        self.settled = true;
        let throttle = Arc::clone(&self.throttle);
        let ip = self.ip;
        let username = std::mem::take(&mut self.username);
        throttle.clear(ip, &username);
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.settled = true;
            let throttle = Arc::clone(&self.throttle);
            let ip = self.ip;
            let username = std::mem::take(&mut self.username);
            throttle.release_attempt(ip, &username);
        }
    }
}

impl LoginThrottle {
    /// 创建使用真实单调时钟的限流器。
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ThrottleState {
                entries: HashMap::new(),
                ip_entries: HashMap::new(),
            }),
            clock: Clock::Real,
        }
    }

    #[cfg(test)]
    fn with_manual_clock() -> Self {
        Self {
            state: Mutex::new(ThrottleState {
                entries: HashMap::new(),
                ip_entries: HashMap::new(),
            }),
            clock: Clock::Manual(Arc::new(Mutex::new(Instant::now()))),
        }
    }

    #[cfg(test)]
    fn advance(&self, duration: Duration) {
        if let Clock::Manual(now) = &self.clock {
            let mut guard = now
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard += duration;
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
    #[cfg(test)]
    pub(crate) fn check(&self, ip: IpAddr, username: &str) -> Option<u64> {
        let now = self.clock.now();
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune_entries(&mut state.entries, now);
        Self::prune_ip_entries(&mut state.ip_entries, now);
        let mut remaining: Option<u64> = None;
        if let Some(record) = state.entries.get_mut(&key) {
            if let Some(locked_until) = record.locked_until {
                if locked_until > now {
                    remaining = Some(remaining_seconds(locked_until, now));
                } else {
                    record.locked_until = None;
                    record.failures = 0;
                }
            }
        }
        if let Some(record) = state.ip_entries.get_mut(&ip) {
            if let Some(locked_until) = record.locked_until {
                if locked_until > now {
                    let ip_remaining = remaining_seconds(locked_until, now);
                    remaining =
                        Some(remaining.map_or(ip_remaining, |value| value.max(ip_remaining)));
                } else {
                    record.locked_until = None;
                    record.failures = 0;
                    record.window_started = now;
                }
            }
        }
        remaining
    }

    /// 原子地检查锁定并预留一次尝试名额（`failures + in_flight` 达到阈值即拒绝）。
    ///
    /// 锁定过期时会先清零失败计数再检查阈值，因此 30/60 秒锁定不会被误当成更长的锁。
    /// 返回的 [`AttemptGuard`] 必须在验证结束后结算（失败/成功），或直接丢弃以释放
    /// 预留名额。
    pub fn begin_attempt(
        self: &Arc<Self>,
        ip: IpAddr,
        username: &str,
    ) -> Result<AttemptGuard, u64> {
        let now = self.clock.now();
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::prune_entries(&mut state.entries, now);
        Self::prune_ip_entries(&mut state.ip_entries, now);
        let mut remaining: Option<u64> = None;
        if let Some(record) = state.entries.get_mut(&key) {
            let mut locked_seconds: Option<u64> = None;
            if let Some(locked_until) = record.locked_until {
                if locked_until > now {
                    locked_seconds = Some(remaining_seconds(locked_until, now));
                } else {
                    // 锁定已过期：先清零失败计数与锁定状态，再检查并发名额。
                    record.locked_until = None;
                    record.failures = 0;
                }
            }
            if locked_seconds.is_none() {
                let effective = record.failures.saturating_add(record.in_flight);
                if effective >= MAX_FAILURES {
                    locked_seconds = Some(lock_seconds_for_failures(effective));
                }
            }
            if let Some(seconds) = locked_seconds {
                remaining = Some(remaining.map_or(seconds, |value| value.max(seconds)));
            }
        }
        if let Some(record) = state.ip_entries.get_mut(&ip) {
            let mut locked_seconds: Option<u64> = None;
            if let Some(locked_until) = record.locked_until {
                if locked_until > now {
                    locked_seconds = Some(remaining_seconds(locked_until, now));
                } else {
                    // IP 级锁定过期：清零失败计数、锁定状态与统计窗口。
                    record.locked_until = None;
                    record.failures = 0;
                    record.window_started = now;
                }
            }
            if now.saturating_duration_since(record.window_started) >= IP_WINDOW {
                record.failures = 0;
                record.window_started = now;
            }
            if locked_seconds.is_none() {
                let effective = record.failures.saturating_add(record.in_flight);
                if effective >= IP_MAX_FAILURES {
                    let exponent = effective - IP_MAX_FAILURES;
                    let multiplier = 1_u64.checked_shl(exponent.min(16)).unwrap_or(u64::MAX);
                    let seconds = IP_BASE_LOCK_SECONDS
                        .saturating_mul(multiplier)
                        .min(IP_MAX_LOCK_SECONDS);
                    locked_seconds = Some(seconds);
                }
            }
            if let Some(seconds) = locked_seconds {
                remaining = Some(remaining.map_or(seconds, |value| value.max(seconds)));
            }
        }
        if let Some(seconds) = remaining {
            return Err(seconds);
        }
        if !state.entries.contains_key(&key) && state.entries.len() >= MAX_ENTRIES {
            Self::evict_entry(&mut state.entries, now);
        }
        let record = state.entries.entry(key).or_insert(FailureRecord {
            failures: 0,
            in_flight: 0,
            locked_until: None,
            last_failure: now,
        });
        record.in_flight = record.in_flight.saturating_add(1);
        record.last_failure = now;

        if !state.ip_entries.contains_key(&ip) && state.ip_entries.len() >= MAX_IP_ENTRIES {
            Self::evict_ip_entry(&mut state.ip_entries, now);
        }
        let ip_record = state.ip_entries.entry(ip).or_insert(IpFailureRecord {
            failures: 0,
            in_flight: 0,
            window_started: now,
            last_failure: now,
            locked_until: None,
        });
        if now.saturating_duration_since(ip_record.window_started) >= IP_WINDOW {
            ip_record.failures = 0;
            ip_record.window_started = now;
        }
        ip_record.in_flight = ip_record.in_flight.saturating_add(1);
        ip_record.last_failure = now;
        Ok(AttemptGuard {
            throttle: Arc::clone(self),
            ip,
            username: username.to_owned(),
            settled: false,
        })
    }

    /// 记录一次登录失败；第 5 次失败后开始锁定，响应本身仍为 401。
    pub fn record_failure(&self, ip: IpAddr, username: &str) {
        let now = self.clock.now();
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
            in_flight: 0,
            locked_until: None,
            last_failure: now,
        });
        if record.locked_until.is_some_and(|until| until <= now) {
            record.locked_until = None;
            record.failures = 0;
        }
        record.in_flight = record.in_flight.saturating_sub(1);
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
            in_flight: 0,
            window_started: now,
            last_failure: now,
            locked_until: None,
        });
        if ip_record.locked_until.is_some_and(|until| until <= now) {
            ip_record.locked_until = None;
            ip_record.failures = 0;
            ip_record.window_started = now;
        }
        if now.saturating_duration_since(ip_record.window_started) >= IP_WINDOW {
            ip_record.failures = 0;
            ip_record.window_started = now;
        }
        ip_record.in_flight = ip_record.in_flight.saturating_sub(1);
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
    pub fn clear(&self, ip: IpAddr, username: &str) {
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.remove(&key);
        if let Some(ip_record) = state.ip_entries.get_mut(&ip) {
            ip_record.in_flight = ip_record.in_flight.saturating_sub(1);
            if ip_record.failures == 0 && ip_record.in_flight == 0 {
                state.ip_entries.remove(&ip);
            }
        }
    }

    /// 释放一次已预留但未得出结论的尝试（内部错误/提前退出路径），不增加失败计数。
    pub fn release_attempt(&self, ip: IpAddr, username: &str) {
        let key = Self::key(ip, username);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut remove_key = false;
        if let Some(record) = state.entries.get_mut(&key) {
            record.in_flight = record.in_flight.saturating_sub(1);
            remove_key = record.failures == 0 && record.in_flight == 0;
        }
        if remove_key {
            state.entries.remove(&key);
        }
        if let Some(ip_record) = state.ip_entries.get_mut(&ip) {
            ip_record.in_flight = ip_record.in_flight.saturating_sub(1);
            if ip_record.failures == 0 && ip_record.in_flight == 0 {
                state.ip_entries.remove(&ip);
            }
        }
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

    #[cfg(test)]
    fn in_flight(&self, ip: IpAddr, username: &str) -> u32 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .entries
            .get(&Self::key(ip, username))
            .map_or(0, |record| record.in_flight)
    }
}

impl Default for LoginThrottle {
    fn default() -> Self {
        Self::new()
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
    use std::sync::Arc;
    use std::time::Duration;

    use super::{IP_MAX_FAILURES, LoginThrottle, MAX_ENTRIES, MAX_FAILURES};

    #[test]
    fn fifth_failure_locks_and_backoff_doubles_to_cap() {
        let throttle = Arc::new(LoginThrottle::new());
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
        let throttle = Arc::new(LoginThrottle::new());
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
        let throttle = Arc::new(LoginThrottle::new());
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let huge = "a".repeat(1_000_000);
        throttle.record_failure(ip, &huge);
        assert_eq!(throttle.len(), 1);
        assert!(std::mem::size_of::<super::ThrottleKey>() <= 64);
    }

    #[test]
    fn entries_are_bounded() {
        let throttle = Arc::new(LoginThrottle::new());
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
        let throttle = Arc::new(LoginThrottle::new());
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
        use super::MAX_IP_ENTRIES;
        let throttle = Arc::new(LoginThrottle::new());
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

    #[test]
    fn begin_attempt_reserves_in_flight_slots_and_bounds_bursts() {
        let throttle = Arc::new(LoginThrottle::new());
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));
        let mut guards = Vec::new();
        for index in 0..MAX_FAILURES {
            let guard = throttle
                .begin_attempt(ip, "admin")
                .expect("reservation must be accepted");
            guards.push(guard);
            let _ = index;
        }
        assert!(
            throttle.begin_attempt(ip, "admin").is_err(),
            "concurrent attempts beyond the failure quota must be rejected before verification"
        );
        // 所有预留以失败结算后，锁定生效且预留计数归零。
        for guard in guards {
            guard.record_failure();
        }
        assert!(throttle.check(ip, "admin").is_some());
        assert_eq!(throttle.in_flight(ip, "admin"), 0);
        // 内部错误/提前退出释放预留：名额归还，不产生失败记录。
        let other = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 8));
        let guard = throttle.begin_attempt(other, "bob").expect("reserve bob");
        drop(guard);
        assert!(!throttle.has_entry(other, "bob"));
        assert_eq!(throttle.check(other, "bob"), None);
        // 成功结算释放预留并清除失败记录。
        let third = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9));
        let guard = throttle
            .begin_attempt(third, "carol")
            .expect("reserve carol");
        guard.clear();
        assert!(!throttle.has_entry(third, "carol"));
        assert_eq!(throttle.check(third, "carol"), None);
    }

    #[test]
    fn expired_username_lock_resets_failures_and_allows_attempt() {
        let throttle = Arc::new(LoginThrottle::with_manual_clock());
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 30));
        for _ in 0..MAX_FAILURES {
            throttle
                .begin_attempt(ip, "alice")
                .expect("reserve")
                .record_failure();
        }
        let retry = throttle.check(ip, "alice").expect("locked");
        assert!((29..=30).contains(&retry), "retry={retry}");
        throttle.advance(Duration::from_secs(31));
        let guard = throttle
            .begin_attempt(ip, "alice")
            .expect("30s lock must expire, not become a longer lock");
        drop(guard);
        assert_eq!(throttle.check(ip, "alice"), None);
        assert_eq!(throttle.in_flight(ip, "alice"), 0);
    }

    #[test]
    fn expired_ip_lock_resets_failures_and_allows_attempt() {
        let throttle = Arc::new(LoginThrottle::with_manual_clock());
        let flooding = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 40));
        for index in 0..IP_MAX_FAILURES {
            throttle
                .begin_attempt(flooding, &format!("spray-{index}"))
                .expect("reserve")
                .record_failure();
        }
        let retry = throttle
            .check(flooding, "brand-new-username")
            .expect("ip locked");
        assert!((59..=60).contains(&retry), "retry={retry}");
        throttle.advance(Duration::from_secs(61));
        let guard = throttle
            .begin_attempt(flooding, "brand-new-username")
            .expect("60s ip lock must expire, not become a longer lock");
        drop(guard);
        assert_eq!(throttle.check(flooding, "brand-new-username"), None);
    }

    #[test]
    fn dropped_guards_release_in_flight_slots_without_settling() {
        let throttle = Arc::new(LoginThrottle::new());
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 50));
        for round in 0..4 {
            let mut guards = Vec::new();
            for _ in 0..MAX_FAILURES {
                guards.push(
                    throttle
                        .begin_attempt(ip, "admin")
                        .expect("reservation must be accepted"),
                );
            }
            assert_eq!(throttle.in_flight(ip, "admin"), MAX_FAILURES);
            assert!(throttle.begin_attempt(ip, "admin").is_err());
            drop(guards);
            assert_eq!(
                throttle.in_flight(ip, "admin"),
                0,
                "dropped guards must return their in-flight slots (round {round})"
            );
            let guard = throttle
                .begin_attempt(ip, "admin")
                .expect("slots must be free immediately after guards are dropped");
            drop(guard);
        }
        assert_eq!(throttle.check(ip, "admin"), None);
    }
}
