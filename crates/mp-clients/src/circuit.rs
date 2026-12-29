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
    /// 每次状态迁移（Closed→Open、Open→HalfOpen、HalfOpen→Closed/Open）与
    /// `reset()` 都自增；旧 epoch 的许可结算会被忽略。
    epoch: u64,
}

/// 按数据源隔离的熔断器（Closed → Open → HalfOpen → Closed/Open）。
///
/// 时间源为 `tokio::time::Instant`，测试可在 paused time 下确定性推进。
///
/// 结算规则：
/// - 只有 [`CircuitBreaker::try_acquire`] 返回的许可可以携带 epoch 结算；
/// - Closed 下非探测许可的失败累计到阈值后打开；
/// - HalfOpen 只接受当前 epoch 的探测许可结算，其它（过期许可、非探测许可、
///   直接调用 `record_success` / `record_failure`）一律忽略；
/// - Open 下的任何结算都忽略。
#[derive(Debug)]
pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    inner: Mutex<CircuitInner>,
}

/// 通过 [`CircuitBreaker::try_acquire`] 获得的请求许可。
///
/// 调用方应调用 [`CircuitPermit::record_success`] 或
/// [`CircuitPermit::record_failure`] 上报结果；若许可在未上报的情况下被
/// 丢弃（例如 future 被取消），半开探测槽位仅在 epoch 仍匹配时被释放，
/// 避免旧探测误释放新状态的槽位。
#[derive(Debug)]
pub struct CircuitPermit<'a> {
    breaker: &'a CircuitBreaker,
    epoch: u64,
    is_probe: bool,
    resolved: bool,
}

impl CircuitPermit<'_> {
    /// 上报成功；过期 epoch 或非当前探测许可的结算会被忽略。
    pub fn record_success(mut self) {
        self.resolved = true;
        self.breaker.settle(self.epoch, self.is_probe, true);
    }

    /// 上报失败；过期 epoch 或非当前探测许可的结算会被忽略。
    pub fn record_failure(mut self) {
        self.resolved = true;
        self.breaker.settle(self.epoch, self.is_probe, false);
    }
}

impl Drop for CircuitPermit<'_> {
    fn drop(&mut self) {
        if !self.resolved {
            self.breaker.release_probe(self.epoch, self.is_probe);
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
                epoch: 0,
            }),
        }
    }

    /// 尝试获取一个请求许可；熔断打开或半开探测已在进行时返回 `None`。
    ///
    /// 半开状态下只有第一个 `try_acquire` 调用能拿到探测许可（`is_probe`）。
    pub fn try_acquire(&self) -> Option<CircuitPermit<'_>> {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        self.refresh(&mut inner, now);
        match inner.state {
            CircuitState::Closed => Some(CircuitPermit {
                breaker: self,
                epoch: inner.epoch,
                is_probe: false,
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
                        epoch: inner.epoch,
                        is_probe: true,
                        resolved: false,
                    })
                }
            }
        }
    }

    /// 是否允许发起请求（兼容旧布尔接口）。
    ///
    /// 仅在 Closed 时返回 `true`；HalfOpen 的探测必须通过
    /// [`Self::try_acquire`] 获取可结算的许可（本方法不占用探测槽位）。
    /// `record_success` / `record_failure` 只对 Closed 状态生效。
    #[must_use]
    pub fn allow(&self) -> bool {
        let now = Instant::now();
        let mut inner = self.lock_inner();
        self.refresh(&mut inner, now);
        inner.state == CircuitState::Closed
    }

    /// 记录一次成功（仅 Closed 状态有效）：清零连续失败计数。
    ///
    /// HalfOpen/Open 下的直接调用被忽略——半开探测只能由当前探测许可结算。
    pub fn record_success(&self) {
        let mut inner = self.lock_inner();
        if inner.state == CircuitState::Closed {
            inner.consecutive_failures = 0;
        }
    }

    /// 记录一次失败（仅 Closed 状态有效）：累计连续失败，达到阈值后打开。
    ///
    /// HalfOpen/Open 下的直接调用被忽略。
    pub fn record_failure(&self) {
        let now = Instant::now();
        let threshold = self.config.failure_threshold.max(1);
        let mut inner = self.lock_inner();
        if inner.state != CircuitState::Closed {
            return;
        }
        inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
        if inner.consecutive_failures >= threshold {
            inner.state = CircuitState::Open;
            inner.opened_at = Some(now);
            inner.probe_in_flight = false;
            inner.epoch = inner.epoch.wrapping_add(1);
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

    /// 重置为 Closed 并清空所有计数与时间记录（epoch 自增，旧许可全部失效）。
    pub fn reset(&self) {
        let mut inner = self.lock_inner();
        let epoch = inner.epoch.wrapping_add(1);
        *inner = CircuitInner {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            opened_at: None,
            probe_in_flight: false,
            epoch,
        };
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
                inner.epoch = inner.epoch.wrapping_add(1);
            }
        }
    }

    fn settle(&self, epoch: u64, is_probe: bool, success: bool) {
        let now = Instant::now();
        let threshold = self.config.failure_threshold.max(1);
        let mut inner = self.lock_inner();
        self.refresh(&mut inner, now);
        if inner.epoch != epoch {
            return;
        }
        match inner.state {
            CircuitState::Closed => {
                if is_probe {
                    return;
                }
                if success {
                    inner.consecutive_failures = 0;
                } else {
                    inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
                    if inner.consecutive_failures >= threshold {
                        inner.state = CircuitState::Open;
                        inner.opened_at = Some(now);
                        inner.probe_in_flight = false;
                        inner.epoch = inner.epoch.wrapping_add(1);
                    }
                }
            }
            CircuitState::HalfOpen => {
                if !is_probe {
                    return;
                }
                inner.probe_in_flight = false;
                if success {
                    inner.state = CircuitState::Closed;
                    inner.consecutive_failures = 0;
                    inner.opened_at = None;
                } else {
                    inner.state = CircuitState::Open;
                    inner.opened_at = Some(now);
                }
                inner.epoch = inner.epoch.wrapping_add(1);
            }
            CircuitState::Open => {}
        }
    }

    fn release_probe(&self, epoch: u64, is_probe: bool) {
        if !is_probe {
            return;
        }
        let mut inner = self.lock_inner();
        if inner.state == CircuitState::HalfOpen && inner.epoch == epoch {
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
        assert!(breaker.try_acquire().is_none());

        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        let probe = breaker.try_acquire().expect("first probe is allowed");
        assert!(breaker.try_acquire().is_none(), "only one probe is allowed");
        assert!(!breaker.allow(), "allow() never claims the half-open probe");

        probe.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.allow());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_half_open_probe_reopens_the_circuit() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        trip(&breaker);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        let probe = breaker.try_acquire().expect("probe permit is issued");
        probe.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.allow());

        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        let probe = breaker.try_acquire().expect("probe permit is issued");
        probe.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn stale_closed_permit_success_cannot_close_open_circuit() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        let stale = breaker.try_acquire().expect("closed permit");
        for _ in 0..5 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);
        stale.record_success();
        assert_eq!(
            breaker.state(),
            CircuitState::Open,
            "stale success permit must not close an opened circuit"
        );
        assert!(!breaker.allow());
    }

    #[tokio::test(start_paused = true)]
    async fn stale_closed_permit_failure_does_not_extend_open_window() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        let stale = breaker.try_acquire().expect("closed permit");
        for _ in 0..5 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);

        tokio::time::advance(Duration::from_secs(20)).await;
        stale.record_failure();
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(
            breaker.state(),
            CircuitState::HalfOpen,
            "stale failure must not reset opened_at"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn half_open_ignores_non_probe_and_stale_settlements() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        let stale_success = breaker.try_acquire().expect("closed permit");
        let stale_failure = breaker.try_acquire().expect("closed permit");
        for _ in 0..5 {
            breaker.record_failure();
        }
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(breaker.state(), CircuitState::HalfOpen);

        // 直接调用 breaker 的 record_* 等同于无归属的非探测结算，必须被忽略。
        breaker.record_success();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        stale_success.record_success();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        stale_failure.record_failure();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);

        let probe = breaker.try_acquire().expect("probe is still available");
        probe.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn stale_probe_after_reset_is_ignored() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        trip(&breaker);
        tokio::time::advance(Duration::from_secs(30)).await;
        let probe = breaker.try_acquire().expect("probe permit");
        breaker.reset();
        assert_eq!(breaker.state(), CircuitState::Closed);

        probe.record_failure();
        assert_eq!(breaker.state(), CircuitState::Closed, "stale probe ignored");
        for _ in 0..4 {
            breaker.record_failure();
        }
        assert_eq!(
            breaker.state(),
            CircuitState::Closed,
            "ignored stale probe failure must not count towards threshold"
        );

        trip(&breaker);
        tokio::time::advance(Duration::from_secs(30)).await;
        let probe = breaker.try_acquire().expect("probe permit");
        breaker.reset();
        probe.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
        for _ in 0..4 {
            breaker.record_failure();
        }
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
    async fn dropped_non_probe_permit_is_a_noop() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig::default());
        {
            let permit = breaker.try_acquire().expect("closed permit");
            drop(permit);
        }
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.try_acquire().is_some());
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
