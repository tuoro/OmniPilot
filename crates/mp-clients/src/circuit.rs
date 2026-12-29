use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// 熔断器默认连续失败阈值。
pub const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 5;
/// 熔断器默认打开持续时间。
pub const DEFAULT_CIRCUIT_OPEN_DURATION: Duration = Duration::from_secs(30);

/// 熔断器状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// 正常放行请求。
    Closed,
    /// 打开状态，拒绝所有请求。
    Open,
    /// 半开状态，仅放行一个探测请求。
    HalfOpen,
}

/// 熔断器配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    /// 连续失败多少次后打开熔断器（至少按 1 生效）。
    pub failure_threshold: u32,
    /// 打开后经过多久进入半开状态。
    pub open_duration: Duration,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
            open_duration: DEFAULT_CIRCUIT_OPEN_DURATION,
        }
    }
}

#[derive(Debug)]
struct CircuitInner {
    state: CircuitState,
    consecutive_failures: u32,
    opened_at: Option<Instant>,
    probe_in_flight: bool,
}

/// 按数据源隔离的熔断器（Closed → Open → HalfOpen → Closed/Open）。
///
/// 时间源为 `tokio::time::Instant`，测试可在 paused time 下确定性推进。
#[derive(Debug)]
pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    inner: Mutex<CircuitInner>,
}

/// 通过 [`CircuitBreaker::try_acquire`] 获得的请求许可。
///
/// 调用方应调用 [`CircuitPermit::record_success`] 或
/// [`CircuitPermit::record_failure`] 上报结果；若许可在未上报的情况下被
/// 丢弃（例如 future 被取消），半开探测槽位会被释放，避免熔断器永久卡死。
#[derive(Debug)]
pub struct CircuitPermit<'a> {
    breaker: &'a CircuitBreaker,
    resolved: bool,
}

impl CircuitPermit<'_> {
    /// 上报成功：关闭熔断器并清零连续失败计数。
    pub fn record_success(mut self) {
        self.resolved = true;
        self.breaker.record_success();
    }

    /// 上报失败：增加连续失败计数，达到阈值或半开探测失败时打开熔断器。
    pub fn record_failure(mut self) {
        self.resolved = true;
        self.breaker.record_failure();
    }
}

impl Drop for CircuitPermit<'_> {
    fn drop(&mut self) {
        if !self.resolved {
            self.breaker.release_probe();
        }
    }
}

impl CircuitBreaker {
    /// 使用给定配置创建熔断器（初始为 Closed）。
    #[must_use]
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(CircuitInner {
                state: CircuitState::Closed,
                consecutive_failures: 0,
                opened_at: None,
                probe_in_flight: false,
            }),
        }
    }

    /// 尝试获取一个请求许可；熔断打开或半开探测已在进行时返回 `None`。
    pub fn try_acquire(&self) -> Option<CircuitPermit<'_>> {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        self.refresh(&mut inner, now);
        match inner.state {
            CircuitState::Closed => Some(CircuitPermit {
                breaker: self,
                resolved: false,
            }),
            CircuitState::Open => None,
            CircuitState::HalfOpen => {
                if inner.probe_in_flight {
                    None
                } else {
                    inner.probe_in_flight = true;
                    Some(CircuitPermit {
                        breaker: self,
                        resolved: false,
                    })
                }
            }
        }
    }

    /// 是否允许发起一次请求。
    ///
    /// 与 [`Self::try_acquire`] 不同，本方法返回的 `true` 会占用半开探测槽位，
    /// 调用方之后必须调用 [`Self::record_success`] 或 [`Self::record_failure`]。
    #[must_use]
    pub fn allow(&self) -> bool {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        self.refresh(&mut inner, now);
        match inner.state {
            CircuitState::Closed => true,
            CircuitState::Open => false,
            CircuitState::HalfOpen => {
                if inner.probe_in_flight {
                    false
                } else {
                    inner.probe_in_flight = true;
                    true
                }
            }
        }
    }

    /// 记录一次成功：状态回到 Closed 并清零连续失败计数。
    pub fn record_success(&self) {
        let mut inner = self.lock_inner();
        inner.state = CircuitState::Closed;
        inner.consecutive_failures = 0;
        inner.opened_at = None;
        inner.probe_in_flight = false;
    }

    /// 记录一次失败。
    ///
    /// Closed 下累计连续失败，达到阈值后打开；HalfOpen 下探测失败立即重新
    /// 打开；Open 下忽略（不延长已打开窗口）。
    pub fn record_failure(&self) {
        let now = Instant::now();
        let threshold = self.config.failure_threshold.max(1);
        let mut inner = self.lock_inner();
        match inner.state {
            CircuitState::Closed => {
                inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
                if inner.consecutive_failures >= threshold {
                    inner.state = CircuitState::Open;
                    inner.opened_at = Some(now);
                    inner.probe_in_flight = false;
                }
            }
            CircuitState::HalfOpen => {
                inner.state = CircuitState::Open;
                inner.opened_at = Some(now);
                inner.probe_in_flight = false;
            }
            CircuitState::Open => {}
        }
    }

    /// 当前状态；打开时间达到 `open_duration` 后会惰性转为 HalfOpen。
    #[must_use]
    pub fn state(&self) -> CircuitState {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        self.refresh(&mut inner, now);
        inner.state
    }

    /// 重置为 Closed 并清空所有计数与时间记录。
    pub fn reset(&self) {
        let mut inner = self.lock_inner();
        inner.state = CircuitState::Closed;
        inner.consecutive_failures = 0;
        inner.opened_at = None;
        inner.probe_in_flight = false;
    }

    fn lock_inner(&self) -> MutexGuard<'_, CircuitInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn refresh(&self, inner: &mut CircuitInner, now: Instant) {
        if inner.state != CircuitState::Open {
            return;
        }
        if let Some(opened_at) = inner.opened_at {
            if now.saturating_duration_since(opened_at) >= self.config.open_duration {
                inner.state = CircuitState::HalfOpen;
                inner.probe_in_flight = false;
            }
        }
    }

    fn release_probe(&self) {
        let mut inner = self.lock_inner();
        if inner.state == CircuitState::HalfOpen {
            inner.probe_in_flight = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{CircuitBreaker, CircuitBreakerConfig, CircuitState};

    fn trip(breaker: &CircuitBreaker) {
        for _ in 0..CircuitBreakerConfig::default().failure_threshold {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);
    }

    #[tokio::test(start_paused = true)]
    async fn five_consecutive_failures_open_the_circuit() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        assert_eq!(breaker.state(), CircuitState::Closed);

        for _ in 0..4 {
            assert!(breaker.allow());
            breaker.record_failure();
            assert_eq!(breaker.state(), CircuitState::Closed);
        }
        assert!(breaker.allow());
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.allow(), "open circuit rejects requests");
        assert!(breaker.try_acquire().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn success_resets_consecutive_failure_count() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        for _ in 0..4 {
            breaker.record_failure();
        }
        breaker.record_success();
        for _ in 0..4 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Closed);
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
    }

    #[tokio::test(start_paused = true)]
    async fn open_transitions_to_half_open_and_allows_one_probe() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        trip(&breaker);

        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.allow(), "still open before open_duration elapses");

        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        assert!(breaker.allow(), "first probe is allowed");
        assert!(!breaker.allow(), "only one half-open probe is allowed");
        assert!(breaker.try_acquire().is_none());

        breaker.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.allow());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_half_open_probe_reopens_the_circuit() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        trip(&breaker);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        assert!(breaker.allow());
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.allow());

        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        let permit = breaker.try_acquire().expect("probe permit is issued");
        permit.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_probe_permit_releases_half_open_slot() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        trip(&breaker);
        tokio::time::advance(Duration::from_secs(30)).await;
        {
            let permit = breaker.try_acquire().expect("probe permit is issued");
            assert!(breaker.try_acquire().is_none(), "probe slot is taken");
            drop(permit);
        }
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        let permit = breaker
            .try_acquire()
            .expect("dropped probe releases the slot");
        permit.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
    }

    #[tokio::test(start_paused = true)]
    async fn closed_permit_failure_counts_towards_threshold() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 2,
            open_duration: Duration::from_secs(5),
        });
        let permit = breaker.try_acquire().expect("closed circuit allows");
        permit.record_failure();
        assert_eq!(breaker.state(), CircuitState::Closed);
        let permit = breaker.try_acquire().expect("closed circuit allows");
        permit.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
    }

    #[tokio::test(start_paused = true)]
    async fn reset_closes_circuit_and_clears_state() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        trip(&breaker);
        breaker.reset();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.allow());
        for _ in 0..4 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Closed);
    }
}
