//! 站点级流控：最小访问间隔、滑动窗口计数、站点并发信号量与熔断状态注册表。
//!
//! 限流状态全部在短临界区 `std::sync::Mutex` 内计算，绝不在持锁期间 `await`：
//! 失败时只计算等待时间、不消耗额度；异步 [`SiteRateLimiter::acquire`] 在锁外
//! 睡眠后重新申请，避免线程迟醒或取消后的过期预约。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use moka::sync::Cache;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::circuit::{CircuitBreaker, CircuitBreakerConfig};
use crate::error::ClientError;

/// 站点控制状态缓存的默认容量上限。
pub const SITE_CONTROL_MAX_CAPACITY: u64 = 512;
/// 站点控制状态的空闲过期时间（65 分钟）。
///
/// 必须大于站点限流窗口的最大配置（3600 秒）：否则长时间空闲后状态被淘汰，
/// 窗口计数丢失会让同一站点在窗口内再次获得完整额度。
const SITE_CONTROL_TIME_TO_IDLE: Duration = Duration::from_secs(65 * 60);
/// 单站点并发上限。
const SITE_PER_SITE_CONCURRENCY: usize = 4;
/// 滑动窗口内保留的请求时间戳硬上限（同时限制生效的 `count` 上限）。
const SITE_RATE_WINDOW_CAPACITY: usize = 1024;
/// DB 读入的窗口长度上限（秒）：极端 i64 值被 clamp，避免 `Instant` 溢出。
const MAX_RATE_INTERVAL_SECS: u64 = 86_400;
/// DB 读入的最小间隔上限（秒）。
const MAX_MIN_INTERVAL_SECS: u64 = 3_600;

/// 单个站点的流控配置（由 `site` 表的三列派生）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteRateLimits {
    /// 滑动计数窗口长度（秒，`limit_interval`）。
    pub interval_secs: Option<u64>,
    /// 窗口内允许的最大请求数（`limit_count`）。
    pub count: Option<u64>,
    /// 相邻请求之间的最小间隔（秒，`limit_seconds`）。
    pub min_interval_secs: Option<u64>,
}

impl SiteRateLimits {
    /// 从站点记录读取三列流控配置；非正数或 `None` 视为未配置。
    #[must_use]
    pub fn from_site(site: &omni_storage::SiteRecord) -> Self {
        let bounded = |value: Option<i64>, max: u64| {
            value
                .and_then(|value| u64::try_from(value).ok())
                .filter(|value| *value > 0)
                .map(|value| value.min(max))
        };
        Self {
            interval_secs: bounded(site.limit_interval, MAX_RATE_INTERVAL_SECS),
            count: bounded(site.limit_count, SITE_RATE_WINDOW_CAPACITY as u64),
            min_interval_secs: bounded(site.limit_seconds, MAX_MIN_INTERVAL_SECS),
        }
    }

    /// 是否启用了任一限流维度。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.min_interval_secs.is_some_and(|value| value > 0) || self.window().is_some()
    }

    /// 生效的窗口 `(窗口秒数, 允许次数)`；两个维度必须同时为正才启用。
    fn window(&self) -> Option<(Duration, usize)> {
        let window = self.interval_secs.unwrap_or(0).min(MAX_RATE_INTERVAL_SECS);
        let count = self.count.unwrap_or(0);
        if window == 0 || count == 0 {
            return None;
        }
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        Some((
            Duration::from_secs(window),
            count.min(SITE_RATE_WINDOW_CAPACITY),
        ))
    }
}

#[derive(Debug, Default)]
struct RateState {
    /// 上一次获准请求的时间（单调时钟）。
    last_started: Option<Instant>,
    /// 当前计数窗口内获准请求的时间（升序，最多 [`SITE_RATE_WINDOW_CAPACITY`] 条）。
    starts: VecDeque<Instant>,
}

/// 单站点限流器：最小间隔 + 滑动窗口计数。
///
/// `try_acquire` 原子检查并记录一次请求；受限时不改变状态，只返回需要等待的时长。
/// `acquire` 在截止时间前循环睡眠重试，超出预算返回 [`ClientError::RateLimited`]。
#[derive(Debug)]
pub struct SiteRateLimiter {
    limits: SiteRateLimits,
    state: Mutex<RateState>,
}

impl SiteRateLimiter {
    /// 以给定初始配置创建限流器。
    #[must_use]
    pub fn new(limits: SiteRateLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(RateState::default()),
        }
    }

    /// 创建时记录的流控配置（实际申请时以传入的 `limits` 为准）。
    #[must_use]
    pub fn limits(&self) -> &SiteRateLimits {
        &self.limits
    }

    fn lock_state(&self) -> MutexGuard<'_, RateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 尝试在 `now` 时刻申请一次请求许可。
    ///
    /// 成功时记录本次请求并返回 `Ok(())`；受限时**不修改任何状态**，返回距离下一次
    /// 可用许可的等待时长。窗口条目数硬上限为 1024，超出部分的 `count` 按 1024 生效。
    pub fn try_acquire(&self, limits: &SiteRateLimits, now: Instant) -> Result<(), Duration> {
        self.try_acquire_inner(limits, now).map(|_| ())
    }

    fn try_acquire_inner(
        &self,
        limits: &SiteRateLimits,
        now: Instant,
    ) -> Result<ReservationMeta, Duration> {
        let min_interval = limits
            .min_interval_secs
            .unwrap_or(0)
            .min(MAX_MIN_INTERVAL_SECS);
        let window = limits.window();
        let mut state = self.lock_state();
        let previous_last_started = state.last_started;
        let mut ready = now;
        if min_interval > 0 {
            if let Some(last) = state.last_started {
                if let Some(next) = last.checked_add(Duration::from_secs(min_interval)) {
                    if next > ready {
                        ready = next;
                    }
                }
            }
        }
        if let Some((window_duration, count)) = window {
            let active_start = state
                .starts
                .iter()
                .position(|start| {
                    start
                        .checked_add(window_duration)
                        .is_none_or(|end| end > now)
                })
                .unwrap_or(state.starts.len());
            let active_len = state.starts.len() - active_start;
            if active_len >= count {
                if let Some(oldest) = state.starts.get(active_start + active_len - count).copied() {
                    if let Some(next) = oldest.checked_add(window_duration) {
                        if next > ready {
                            ready = next;
                        }
                    }
                }
            }
        }
        if ready > now {
            return Err(ready - now);
        }
        // 成功：记录本次请求并清理窗口内已过期的条目。
        state.last_started = Some(now);
        if let Some((window_duration, count)) = window {
            while let Some(front) = state.starts.front().copied() {
                if front
                    .checked_add(window_duration)
                    .is_some_and(|end| end <= now)
                {
                    state.starts.pop_front();
                } else {
                    break;
                }
            }
            state.starts.push_back(now);
            while state.starts.len() > count {
                state.starts.pop_front();
            }
        }
        Ok(ReservationMeta {
            recorded_at: now,
            previous_last_started,
            window,
        })
    }

    fn refund(&self, meta: &ReservationMeta) {
        let mut state = self.lock_state();
        let was_latest = state.last_started == Some(meta.recorded_at);
        if let Some(position) = state
            .starts
            .iter()
            .rposition(|start| *start == meta.recorded_at)
        {
            state.starts.remove(position);
        }
        if was_latest {
            state.last_started = if meta.window.is_some() {
                state.starts.back().copied().or(meta.previous_last_started)
            } else {
                meta.previous_last_started
            };
        }
    }

    /// 在 `deadline` 之前取得一次请求许可（带取消退还的预约）。
    ///
    /// 若所需等待会让当前时刻达到或超过截止时间，立即返回
    /// [`ClientError::RateLimited`]（不睡眠、不消耗额度）。返回的预约在 `commit`
    /// 前被取消（future 取消、信号量获取失败或超时）会自动退还本次限流时间戳，
    /// 防止未真正发出的请求白白扣光窗口配额。
    pub(crate) async fn acquire_reservation(
        &self,
        limits: &SiteRateLimits,
        deadline: Instant,
    ) -> Result<RateReservation<'_>, ClientError> {
        loop {
            let now = Instant::now();
            match self.try_acquire_inner(limits, now) {
                Ok(meta) => {
                    return Ok(RateReservation {
                        limiter: self,
                        meta,
                        committed: false,
                    });
                }
                Err(wait) => {
                    if now.checked_add(wait).is_none_or(|at| at >= deadline) {
                        return Err(ClientError::RateLimited {
                            retry_after_ms: duration_millis(wait),
                        });
                    }
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }

    /// 在 `deadline` 之前取得一次请求许可。
    ///
    /// 若所需等待会让当前时刻达到或超过截止时间，立即返回
    /// [`ClientError::RateLimited`]（不睡眠、不消耗额度）。
    pub async fn acquire(
        &self,
        limits: &SiteRateLimits,
        deadline: Instant,
    ) -> Result<(), ClientError> {
        self.acquire_reservation(limits, deadline)
            .await
            .map(RateReservation::commit)
    }
}

/// 一次已记录的限流预约；未 `commit` 即 Drop 时退还时间戳。
#[derive(Debug)]
pub(crate) struct RateReservation<'a> {
    limiter: &'a SiteRateLimiter,
    meta: ReservationMeta,
    committed: bool,
}

impl RateReservation<'_> {
    /// 确认请求真正发出，保留本次限流配额消耗。
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for RateReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.limiter.refund(&self.meta);
        }
    }
}

#[derive(Debug)]
struct ReservationMeta {
    recorded_at: Instant,
    previous_last_started: Option<Instant>,
    window: Option<(Duration, usize)>,
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// 单站点的全部控制状态：熔断器、站点并发信号量与限流器。
#[derive(Debug)]
pub struct SiteControlState {
    /// 站点级熔断器（默认阈值 5、打开 30 秒）。
    pub breaker: CircuitBreaker,
    /// 单站点并发信号量（容量 4）。
    pub semaphore: Arc<Semaphore>,
    /// 站点级限流器。
    pub limiter: SiteRateLimiter,
}

impl SiteControlState {
    /// 以给定流控配置创建状态。
    #[must_use]
    pub fn new(limits: SiteRateLimits) -> Self {
        Self {
            breaker: CircuitBreaker::new(CircuitBreakerConfig::default()),
            semaphore: Arc::new(Semaphore::new(SITE_PER_SITE_CONCURRENCY)),
            limiter: SiteRateLimiter::new(limits),
        }
    }
}

/// 按站点 ID 隔离的控制状态缓存（moka sync，容量 512，空闲 65 分钟过期）。
#[derive(Debug, Clone)]
pub struct SiteControlRegistry {
    cache: Cache<i64, Arc<SiteControlState>>,
}

impl SiteControlRegistry {
    /// 创建空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(SITE_CONTROL_MAX_CAPACITY)
                .time_to_idle(SITE_CONTROL_TIME_TO_IDLE)
                .build(),
        }
    }

    /// 取得（或创建）站点的控制状态。已存在时忽略 `limits` 并返回缓存状态。
    #[must_use]
    pub fn state(&self, site_id: i64, limits: SiteRateLimits) -> Arc<SiteControlState> {
        self.cache
            .get_with(site_id, || Arc::new(SiteControlState::new(limits)))
    }

    /// 淘汰单个站点的状态（站点被修改/删除后调用）。
    pub fn evict(&self, site_id: i64) {
        self.cache.invalidate(&site_id);
    }

    /// 清空全部站点状态。
    pub fn clear(&self) {
        self.cache.invalidate_all();
    }

    /// 当前缓存中的站点状态数量。
    #[must_use]
    pub fn len(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }

    /// 缓存是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for SiteControlRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(
        interval_secs: Option<u64>,
        count: Option<u64>,
        min_interval_secs: Option<u64>,
    ) -> SiteRateLimits {
        SiteRateLimits {
            interval_secs,
            count,
            min_interval_secs,
        }
    }

    #[test]
    fn min_interval_is_enforced_without_mutating_on_failure() {
        let limiter = SiteRateLimiter::new(limits(None, None, Some(2)));
        let config = limits(None, None, Some(2));
        let start = Instant::now();
        assert_eq!(limiter.try_acquire(&config, start), Ok(()));
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(1)),
            Err(Duration::from_secs(1))
        );
        // 失败没有消耗额度：刚好到间隔时刻即可获得许可。
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(2)),
            Ok(())
        );
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(3)),
            Err(Duration::from_secs(1))
        );
    }

    #[test]
    fn window_limits_count_and_slides() {
        let limiter = SiteRateLimiter::new(limits(Some(10), Some(2), None));
        let config = limits(Some(10), Some(2), None);
        let start = Instant::now();
        assert_eq!(limiter.try_acquire(&config, start), Ok(()));
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(1)),
            Ok(())
        );
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(2)),
            Err(Duration::from_secs(8))
        );
        // 窗口滑动：t=0 的请求在 t=10 已过期，t=1 的请求在 t=11 过期。
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(10)),
            Ok(())
        );
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(11)),
            Ok(())
        );
        // 此时窗口内是 t=10、t=11 两条，最老的 t=10 到 t=20 才过期。
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(12)),
            Err(Duration::from_secs(8))
        );
        assert_eq!(
            limiter.try_acquire(&config, start + Duration::from_secs(20)),
            Ok(())
        );
    }

    #[test]
    fn disabled_or_partial_limits_never_block() {
        let limiter = SiteRateLimiter::new(SiteRateLimits::default());
        let start = Instant::now();
        for config in [
            SiteRateLimits::default(),
            limits(Some(10), None, None),
            limits(None, Some(2), None),
            limits(Some(10), Some(0), Some(0)),
        ] {
            for _ in 0..10 {
                assert_eq!(limiter.try_acquire(&config, start), Ok(()));
            }
        }
    }

    #[test]
    fn window_entries_are_hard_capped() {
        let config = limits(Some(3600), Some(100_000), None);
        let limiter = SiteRateLimiter::new(config.clone());
        let start = Instant::now();
        for index in 0..SITE_RATE_WINDOW_CAPACITY {
            assert_eq_ok(limiter.try_acquire(&config, start + Duration::from_secs(index as u64)));
        }
        let state = limiter.lock_state();
        assert_eq!(state.starts.len(), SITE_RATE_WINDOW_CAPACITY);
        drop(state);
        // 达到硬上限后按上限次数节流，不会无界增长。
        assert!(
            limiter
                .try_acquire(&config, start + Duration::from_secs(2000))
                .is_err()
        );
    }

    fn assert_eq_ok(result: Result<(), Duration>) {
        assert!(result.is_ok(), "expected permit, got {result:?}");
    }

    #[test]
    fn registry_isolates_sites_and_evicts() {
        let registry = SiteControlRegistry::new();
        assert!(registry.is_empty());
        let first = registry.state(1, SiteRateLimits::default());
        let same = registry.state(1, SiteRateLimits::default());
        let other = registry.state(2, SiteRateLimits::default());
        assert!(Arc::ptr_eq(&first, &same));
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(registry.len(), 2);

        // 站点 1 连续失败打开熔断，不影响站点 2。
        for _ in 0..5 {
            let permit = first
                .breaker
                .try_acquire()
                .expect("closed breaker issues a permit");
            permit.record_failure();
        }
        assert!(first.breaker.try_acquire().is_none());
        assert!(other.breaker.try_acquire().is_some());

        registry.evict(1);
        let fresh = registry.state(1, SiteRateLimits::default());
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert!(fresh.breaker.try_acquire().is_some());

        registry.clear();
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn control_state_idle_timeout_outlives_the_maximum_rate_window() {
        // 最大限流窗口为 3600 秒，状态空闲过期时间必须更长（65 分钟）。
        assert!(SITE_CONTROL_TIME_TO_IDLE >= Duration::from_secs(3600));
        assert_eq!(SITE_CONTROL_TIME_TO_IDLE, Duration::from_secs(65 * 60));
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_spaces_high_concurrency_requests_without_deadlock() {
        let limiter = Arc::new(SiteRateLimiter::new(limits(None, None, Some(1))));
        let config = limits(None, None, Some(1));
        let start = Instant::now();
        let deadline = start + Duration::from_secs(60);
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let limiter = Arc::clone(&limiter);
            let config = config.clone();
            tasks.push(tokio::spawn(async move {
                limiter.acquire(&config, deadline).await
            }));
        }
        for task in tasks {
            task.await
                .expect("limiter task does not panic")
                .expect("permit acquired before deadline");
        }
        let elapsed = start.elapsed();
        // 第一次立即获得，其后 15 次各等待 1 秒。
        assert!(elapsed >= Duration::from_secs(15), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_secs(20), "elapsed {elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_reports_rate_limited_instead_of_hanging() {
        let limiter = SiteRateLimiter::new(limits(None, None, Some(5)));
        let config = limits(None, None, Some(5));
        let start = Instant::now();
        limiter
            .acquire(&config, start + Duration::from_secs(30))
            .await
            .expect("first permit is immediate");
        let error = limiter
            .acquire(&config, Instant::now() + Duration::from_secs(1))
            .await
            .expect_err("wait exceeds the deadline");
        match error {
            ClientError::RateLimited { retry_after_ms } => {
                assert!(
                    (4000..=5000).contains(&retry_after_ms),
                    "retry_after_ms {retry_after_ms}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(Instant::now() - start < Duration::from_secs(1));
    }
    #[tokio::test(start_paused = true)]
    async fn cancelled_reservation_refunds_rate_quota() {
        let config = limits(Some(3600), Some(1), None);
        let limiter = SiteRateLimiter::new(config.clone());
        let deadline = Instant::now() + Duration::from_secs(7200);
        {
            let reservation = limiter
                .acquire_reservation(&config, deadline)
                .await
                .expect("first reservation is immediate");
            drop(reservation);
        }
        let reservation = limiter
            .acquire_reservation(&config, deadline)
            .await
            .expect("cancelled reservation must refund the only slot");
        reservation.commit();
        let error = limiter
            .acquire_reservation(&config, Instant::now() + Duration::from_millis(100))
            .await
            .expect_err("committed reservation consumes the slot");
        assert!(matches!(error, ClientError::RateLimited { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_reservation_refunds_min_interval() {
        let config = limits(None, None, Some(10));
        let limiter = SiteRateLimiter::new(config.clone());
        let deadline = Instant::now() + Duration::from_secs(60);
        {
            let reservation = limiter
                .acquire_reservation(&config, deadline)
                .await
                .expect("first reservation is immediate");
            drop(reservation);
        }
        let started = Instant::now();
        let reservation = limiter
            .acquire_reservation(&config, Instant::now() + Duration::from_secs(1))
            .await
            .expect("refund must restore the min interval slot");
        reservation.commit();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn extreme_rate_limits_are_clamped_without_overflow() {
        let site = omni_storage::SiteRecord {
            id: 1,
            name: "Extreme".to_owned(),
            domain: "extreme.test".to_owned(),
            url: "https://extreme.test".to_owned(),
            priority: 1,
            rss: None,
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note: None,
            limit_interval: Some(i64::MAX),
            limit_count: Some(i64::MAX),
            limit_seconds: Some(i64::MAX),
            timeout: 10,
            is_active: true,
            updated_at: 0,
        };
        let clamped = SiteRateLimits::from_site(&site);
        assert_eq!(clamped.interval_secs, Some(MAX_RATE_INTERVAL_SECS));
        assert_eq!(clamped.count, Some(SITE_RATE_WINDOW_CAPACITY as u64));
        assert_eq!(clamped.min_interval_secs, Some(MAX_MIN_INTERVAL_SECS));

        let config = limits(Some(u64::MAX), Some(u64::MAX), Some(u64::MAX));
        let limiter = SiteRateLimiter::new(config.clone());
        let start = Instant::now();
        assert_eq!(limiter.try_acquire(&config, start), Ok(()));
        let wait = limiter
            .try_acquire(&config, start + Duration::from_secs(1))
            .expect_err("min interval must clamp and still throttle");
        assert_eq!(wait, Duration::from_secs(MAX_MIN_INTERVAL_SECS - 1));
    }
}
