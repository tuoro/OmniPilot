//! 可选（默认关闭）播放智能限速引擎。
//!
//! 核心是“目标状态 + 单一路径对账”：
//! - 每个方向独立计算目标（上传由 WAN 决定，下载由 LAN 决定），冷却按方向保持；
//! - 每个方向用纯函数 [`plan_direction`] 处理基线/目标/外部改动/恢复；
//! - 一次对账只读一个 [`TransferSnapshot`]，同一快照用于限速、校验与预检；
//! - 每个下载器只有一个 `next_check_at`：目标变化立即对账，成功 5 秒后再查，
//!   失败按 5/10/20/40/60 秒退避。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use omni_clients::{
    DirectionLimitUpdate, DownloaderDriver, HttpClient, QB_ALT_SPEED_ENABLED,
    QB_TCP_OVERHEAD_NOT_LIMITED, QB_UTP_RATE_NOT_LIMITED, TransferSnapshot,
};
use omni_core::{PlaybackSessionSnapshot, PlaybackSessionTracker};
use omni_storage::{
    DownloaderKind, DownloaderRecord, DownloaderRepo, PlaybackThrottleConfig,
    PlaybackThrottleConfigPatch, PlaybackThrottleRepo, PlaybackThrottleState, StorageError,
    unix_now,
};
use serde::Serialize;
use thiserror::Error;
use tokio::task::JoinHandle;

/// 单路未知码率 WAN 会话的兜底码率（12 Mbps）。
pub const DEFAULT_WAN_BITRATE_BPS: u64 = 12_000_000;
/// 实效校验容差（64 KiB/s）。
pub const VERIFICATION_TOLERANCE_BYTES: u64 = 65_536;
/// 实效校验倍率容差（1.25x）。
pub const VERIFICATION_TOLERANCE_FACTOR: f64 = 1.25;
/// 默认后台 tick 间隔。
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(1);
/// 默认成功对账后的复查间隔（5 秒）。
pub const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// 诊断码：疑似 uTP/TCP 开销绕过。
pub const DIAG_UTP_OR_OVERHEAD_BYPASS: &str = "utp_or_overhead_bypass_suspected";
/// 诊断码：下载器当前限速被外部覆盖。
pub const DIAG_EXTERNAL_LIMIT_OVERRIDDEN: &str = "external_limit_overridden";
/// 诊断码：实际上传/下载速度超过阈值。
pub const DIAG_THROUGHPUT_EXCEEDS_LIMIT: &str = "throughput_exceeds_limit";
/// 诊断码：下载器读取/写入失败。
pub const DIAG_CHECK_FAILED: &str = "check_failed";

/// 播放智能限速错误。
#[derive(Debug, Error)]
pub enum PlaybackThrottleError {
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 下载器不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 输入不合法。
    #[error("invalid {field}: {message}")]
    InvalidInput {
        /// 字段名。
        field: &'static str,
        /// 安全摘要。
        message: String,
    },
    /// 内部错误。
    #[error("internal error: {0}")]
    Internal(String),
}

/// 单个方向的运行状态视图。
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackThrottleDirectionStatus {
    /// 用户原始限速（字节/秒；禁用时也可能非零）。
    pub baseline_limit_bytes: Option<i64>,
    /// 用户原始限速是否启用。
    pub baseline_limit_enabled: Option<bool>,
    /// 本次已确认写入的限速（字节/秒）。
    pub applied_limit_bytes: Option<i64>,
    /// 最近一次观测到的速度（字节/秒）。
    pub observed_bps: Option<i64>,
    /// 最近一次速率校验是否通过。
    pub verification_ok: Option<bool>,
    /// 最近一次校验诊断码。
    pub diagnostic: Option<String>,
}

/// 单个下载器的运行状态视图（脱敏，无凭据/路径）。
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackThrottleDownloaderStatus {
    /// 下载器主键。
    pub downloader_id: i64,
    /// 下载器名称。
    pub name: String,
    /// 下载器类型（`qbittorrent` / `transmission`）。
    pub kind: &'static str,
    /// 是否仍占用该下载器（账本行存在）。
    pub active: bool,
    /// 上传方向状态。
    pub upload: PlaybackThrottleDirectionStatus,
    /// 下载方向状态。
    pub download: PlaybackThrottleDirectionStatus,
    /// 备用限速模式是否生效（仅 qBittorrent 有明确判断）。
    pub alt_speed_enabled: Option<bool>,
}

/// 播放智能限速总览状态。
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackThrottleStatus {
    /// 当前配置。
    pub config: PlaybackThrottleConfig,
    /// 当前 WAN 播放会话数。
    pub wan_sessions: usize,
    /// 当前 LAN 播放会话数。
    pub lan_sessions: usize,
    /// 当前 WAN 会话总码率（比特/秒）。
    pub wan_total_bitrate_bps: u64,
    /// 冷却剩余秒数（若有）。
    pub restore_pending_secs: Option<u64>,
    /// 各下载器状态。
    pub downloaders: Vec<PlaybackThrottleDownloaderStatus>,
}

/// 单个下载器的预检结果。
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackThrottlePreflightEntry {
    /// 下载器主键。
    pub downloader_id: i64,
    /// 下载器名称。
    pub name: String,
    /// 下载器类型。
    pub kind: &'static str,
    /// 预检是否成功。
    pub ok: bool,
    /// 失败时的安全错误码（`preflight_failed`）。
    pub error: Option<&'static str>,
    /// 绕过风险码列表。
    pub bypass_risks: Vec<String>,
    /// 当前下载限速（字节/秒）。
    pub download_limit_bytes: u64,
    /// 当前下载限速是否启用。
    pub download_limit_enabled: bool,
    /// 当前上传限速（字节/秒）。
    pub upload_limit_bytes: u64,
    /// 当前上传限速是否启用。
    pub upload_limit_enabled: bool,
    /// qBittorrent `limit_utp_rate`（Transmission 为 `None`）。
    pub utp_rate_limited: Option<bool>,
    /// qBittorrent `limit_tcp_overhead`（Transmission 为 `None`）。
    pub tcp_overhead_limited: Option<bool>,
    /// 备用限速模式是否生效。
    pub alt_speed_enabled: Option<bool>,
}

/// 播放智能限速服务（可克隆共享，内部串行化所有外部副作用）。
#[derive(Clone)]
pub struct PlaybackThrottleService {
    inner: Arc<Inner>,
}

/// 两个方向的对账目标；`Default` 表示“全部放手”。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Target {
    upload: Option<u64>,
    download: Option<u64>,
}

impl Target {
    fn is_release(self) -> bool {
        self.upload.is_none() && self.download.is_none()
    }
}

/// 单方向账本：基线、目标、最后一次确认写入值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DirectionLedger {
    baseline: Option<DirectionLimitUpdate>,
    target: Option<u64>,
    applied: Option<u64>,
}

impl DirectionLedger {
    fn owns(&self) -> bool {
        self.target.is_some() || self.applied.is_some()
    }
}

/// 纯函数规划结果：新账本（尚未记录 applied）与需要写入的值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirectionPlan {
    ledger: DirectionLedger,
    write: Option<DirectionLimitUpdate>,
}

/// 单方向纯函数：给定账本、当前常规限速、期望目标（已量化，None=放手），
/// 返回新账本与要写入下载器的值。
fn plan_direction(
    ledger: DirectionLedger,
    current: DirectionLimitUpdate,
    desired: Option<u64>,
) -> DirectionPlan {
    let current_eff = current.effective_bytes();
    let owns = ledger.owns();
    let is_ours = ledger.target.is_some_and(|value| current_eff == value)
        || ledger.applied.is_some_and(|value| current_eff == value);
    match desired {
        Some(desired) => {
            let baseline = if ledger.baseline.is_none() || (owns && !is_ours) {
                current
            } else {
                ledger.baseline.unwrap_or(current)
            };
            let baseline_eff = baseline.effective_bytes();
            let target = if baseline_eff > 0 {
                desired.min(baseline_eff)
            } else {
                desired
            };
            let write = (current_eff != target).then_some(DirectionLimitUpdate {
                limit_bytes: target,
                enabled: true,
            });
            DirectionPlan {
                ledger: DirectionLedger {
                    baseline: Some(baseline),
                    target: Some(target),
                    applied: ledger.applied,
                },
                write,
            }
        }
        None => {
            if !owns {
                return DirectionPlan {
                    ledger,
                    write: None,
                };
            }
            let write = if is_ours {
                ledger
                    .baseline
                    .filter(|baseline| current_eff != baseline.effective_bytes())
            } else {
                None
            };
            DirectionPlan {
                ledger: DirectionLedger {
                    baseline: ledger.baseline,
                    target: None,
                    applied: ledger.applied,
                },
                write,
            }
        }
    }
}

#[derive(Debug, Default)]
struct Cooldown {
    last_value: Option<u64>,
    last_needed_at: Option<Instant>,
}

impl Cooldown {
    fn desired(&mut self, desired: Option<u64>, now: Instant, cooldown: Duration) -> Option<u64> {
        if let Some(value) = desired {
            self.last_value = Some(value);
            self.last_needed_at = Some(now);
            return Some(value);
        }
        if let (Some(value), Some(at)) = (self.last_value, self.last_needed_at) {
            if now.saturating_duration_since(at) < cooldown {
                return Some(value);
            }
        }
        self.last_value = None;
        self.last_needed_at = None;
        None
    }

    fn remaining(&self, now: Instant, cooldown: Duration) -> Option<u64> {
        let at = self.last_needed_at?;
        self.last_value?;
        let remaining = cooldown.saturating_sub(now.saturating_duration_since(at));
        (!remaining.is_zero()).then(|| remaining.as_secs().max(1))
    }

    fn clear(&mut self) {
        self.last_value = None;
        self.last_needed_at = None;
    }
}

#[derive(Debug, Default)]
struct DirectionRuntime {
    observed_bps: Option<i64>,
    verification_ok: Option<bool>,
    diagnostic: Option<String>,
}

#[derive(Debug, Default)]
struct DownloaderRuntime {
    next_check_at: Option<Instant>,
    failure_streak: u32,
    last_target: Option<Target>,
    alt_speed_enabled: Option<bool>,
    upload: DirectionRuntime,
    download: DirectionRuntime,
}

#[derive(Debug, Default)]
struct Runtime {
    config: Option<PlaybackThrottleConfig>,
    has_states: bool,
    manual_release: bool,
    upload_cooldown: Cooldown,
    download_cooldown: Cooldown,
    downloaders: HashMap<i64, DownloaderRuntime>,
    ticker: Option<JoinHandle<()>>,
}

struct Inner {
    repo: PlaybackThrottleRepo,
    downloaders: DownloaderRepo,
    http: HttpClient,
    sessions: PlaybackSessionTracker,
    operation_lock: tokio::sync::Mutex<()>,
    runtime: Mutex<Runtime>,
    check_interval: Duration,
    tick_interval: Duration,
}

impl std::fmt::Debug for PlaybackThrottleService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PlaybackThrottleService")
            .field("sessions", &self.inner.sessions.len())
            .finish_non_exhaustive()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let handle = {
            let mut runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
            runtime.ticker.take()
        };
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

impl PlaybackThrottleService {
    /// 构造服务（配置由 `recover_stale_throttles` 启动时读入内存，不自动启动 ticker）。
    #[must_use]
    pub fn new(
        repo: PlaybackThrottleRepo,
        downloaders: DownloaderRepo,
        http: HttpClient,
        sessions: PlaybackSessionTracker,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                repo,
                downloaders,
                http,
                sessions,
                operation_lock: tokio::sync::Mutex::new(()),
                runtime: Mutex::new(Runtime::default()),
                check_interval: DEFAULT_CHECK_INTERVAL,
                tick_interval: DEFAULT_TICK_INTERVAL,
            }),
        }
    }

    /// 共享的活跃播放会话注册表。
    #[must_use]
    pub fn sessions(&self) -> PlaybackSessionTracker {
        self.inner.sessions.clone()
    }

    /// 覆盖成功对账后的复查间隔（仅测试/调优使用；失败退避按同一基准缩放）。
    #[must_use]
    pub fn with_check_interval(mut self, interval: Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.check_interval = interval.max(Duration::from_millis(1));
        }
        self
    }

    /// 覆盖后台 tick 间隔（需在 `start` 前调用）。
    #[must_use]
    pub fn with_tick_interval(mut self, interval: Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.tick_interval = interval.max(Duration::from_millis(50));
        }
        self
    }

    /// 启动后台 ticker（幂等；Drop 时自动中止）。
    pub fn start(&self) {
        let mut runtime = self.inner.runtime_lock();
        if runtime.ticker.is_some() {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let interval = self.inner.tick_interval;
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                if let Err(error) = inner.tick().await {
                    tracing::debug!("playback throttle tick failed: {error}");
                }
            }
        });
        runtime.ticker = Some(handle);
    }

    /// 执行一次完整评估（由后台 ticker、配置变更或测试直接触发）。
    pub async fn tick(&self) -> Result<(), PlaybackThrottleError> {
        self.inner.tick().await
    }

    /// 启动时崩溃恢复：读入配置，立即释放全部残留账本。
    pub async fn recover_stale_throttles(&self) -> Result<(), PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let config = self.inner.repo.get_config().await?;
        {
            let mut runtime = self.inner.runtime_lock();
            runtime.config = Some(config);
            runtime.manual_release = false;
            runtime.upload_cooldown.clear();
            runtime.download_cooldown.clear();
        }
        self.inner
            .scan(Target::default(), true, Instant::now())
            .await
    }

    /// 管理员手动一键解除全部限速；播放尚未结束时锁存到本轮播放全部结束。
    pub async fn restore_all(&self) -> Result<(), PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let has_sessions = !self.inner.sessions.snapshot().is_empty();
        {
            let mut runtime = self.inner.runtime_lock();
            runtime.manual_release = has_sessions;
            runtime.upload_cooldown.clear();
            runtime.download_cooldown.clear();
        }
        self.inner
            .scan(Target::default(), true, Instant::now())
            .await
    }

    /// 下载器删除前调用：尽力恢复；失败只记 warn，不阻止删除。
    pub async fn release_downloader(
        &self,
        downloader_id: i64,
    ) -> Result<(), PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        if let Err(error) = self
            .inner
            .release_downloader_locked(downloader_id, Instant::now())
            .await
        {
            tracing::warn!(
                downloader_id,
                "playback throttle release before downloader delete failed: {error}"
            );
        }
        Ok(())
    }

    /// 读取总览状态（不触发下载器网络调用）。
    pub async fn status(&self) -> Result<PlaybackThrottleStatus, PlaybackThrottleError> {
        let (config, restore_pending_secs) = {
            let runtime = self.inner.runtime_lock();
            let config = runtime.config.clone().unwrap_or_default();
            let cooldown = Duration::from_secs(u64::try_from(config.cooldown_secs).unwrap_or(45));
            let now = Instant::now();
            let pending = match (
                runtime.upload_cooldown.remaining(now, cooldown),
                runtime.download_cooldown.remaining(now, cooldown),
            ) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            (config, pending)
        };
        let snapshots = self.inner.sessions.snapshot();
        let (wan_sessions, lan_sessions, wan_total_bitrate_bps) = summarize_sessions(&snapshots);
        let states = self.inner.repo.list_states().await?;
        let downloaders = self.inner.status_downloaders(&config, &states).await?;
        Ok(PlaybackThrottleStatus {
            config,
            wan_sessions,
            lan_sessions,
            wan_total_bitrate_bps,
            restore_pending_secs,
            downloaders,
        })
    }

    /// 更新配置并立即按新目标对账一次。
    pub async fn update_config(
        &self,
        patch: PlaybackThrottleConfigPatch,
    ) -> Result<PlaybackThrottleStatus, PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let updated = self.inner.repo.update_config(&patch).await?;
        {
            let mut runtime = self.inner.runtime_lock();
            runtime.config = Some(updated.clone());
            runtime.manual_release = false;
            runtime.upload_cooldown.clear();
            runtime.download_cooldown.clear();
            for downloader in runtime.downloaders.values_mut() {
                downloader.next_check_at = None;
                downloader.last_target = None;
            }
        }
        if updated.enabled {
            if let Err(error) = self.inner.evaluate_locked().await {
                tracing::debug!("playback throttle immediate evaluate failed: {error}");
            }
        } else {
            self.inner
                .scan(Target::default(), true, Instant::now())
                .await?;
        }
        drop(_guard);
        self.status().await
    }

    /// 对目标下载器实时执行只读能力预检（复用同一快照读取）。
    pub async fn preflight(
        &self,
        downloader_ids: Option<Vec<i64>>,
    ) -> Result<Vec<PlaybackThrottlePreflightEntry>, PlaybackThrottleError> {
        let records = self.inner.preflight_targets(downloader_ids).await?;
        let mut entries = Vec::with_capacity(records.len());
        for record in records {
            entries.push(self.inner.preflight_one(&record).await);
        }
        Ok(entries)
    }
}

impl Inner {
    fn runtime_lock(&self) -> MutexGuard<'_, Runtime> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn tick(&self) -> Result<(), PlaybackThrottleError> {
        let _guard = self.operation_lock.lock().await;
        self.evaluate_locked().await
    }

    fn backoff_delay(&self, streak: u32) -> Duration {
        let multiplier = match streak {
            0 | 1 => 1,
            2 => 2,
            3 => 4,
            4 => 8,
            _ => 12,
        };
        self.check_interval.saturating_mul(multiplier)
    }

    fn should_reconcile(
        &self,
        downloader_id: i64,
        target: Target,
        ignore_next_check: bool,
        now: Instant,
    ) -> bool {
        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(downloader_id).or_default();
        if ignore_next_check || downloader.last_target != Some(target) {
            downloader.last_target = Some(target);
            downloader.next_check_at = None;
            return true;
        }
        match downloader.next_check_at {
            Some(at) if now < at => false,
            _ => {
                downloader.next_check_at = None;
                true
            }
        }
    }

    fn mark_reconcile_result(
        &self,
        downloader_id: i64,
        now: Instant,
        result: &Result<(), PlaybackThrottleError>,
    ) {
        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(downloader_id).or_default();
        match result {
            Ok(()) => {
                downloader.next_check_at = Some(now + self.check_interval);
                downloader.failure_streak = 0;
            }
            Err(error) => {
                downloader.failure_streak = downloader.failure_streak.saturating_add(1);
                downloader.next_check_at =
                    Some(now + self.backoff_delay(downloader.failure_streak));
                if downloader.failure_streak == 1 {
                    tracing::warn!(
                        downloader_id,
                        "playback throttle downloader failed: {error}"
                    );
                } else {
                    tracing::debug!(
                        downloader_id,
                        failure_streak = downloader.failure_streak,
                        "playback throttle downloader still failing: {error}"
                    );
                }
            }
        }
    }

    async fn reconcile_with_runtime(
        &self,
        record: &DownloaderRecord,
        target: Target,
        now: Instant,
    ) {
        let result = self
            .reconcile_downloader(record, target, now, unix_now())
            .await;
        self.mark_reconcile_result(record.id, now, &result);
    }

    async fn refresh_has_states(&self) -> Result<(), PlaybackThrottleError> {
        let has_states = !self.repo.list_states().await?.is_empty();
        self.runtime_lock().has_states = has_states;
        Ok(())
    }

    /// 唯一扫描入口：遍历“目标下载器 ∪ 有账本的下载器”。
    ///
    /// 属于目标的用 `target`，其余用“全部放手”；`ignore_next_check` 用于
    /// 关闭功能、手动解除、启动恢复等必须立即尝试的场景。
    async fn scan(
        &self,
        target: Target,
        ignore_next_check: bool,
        now: Instant,
    ) -> Result<(), PlaybackThrottleError> {
        let (has_states, config) = {
            let runtime = self.runtime_lock();
            (
                runtime.has_states,
                runtime.config.clone().unwrap_or_default(),
            )
        };
        if target.is_release() && !has_states && !ignore_next_check {
            return Ok(());
        }
        let states = self.repo.list_states().await?;
        let target_records = if target.is_release() {
            Vec::new()
        } else {
            self.target_downloaders(&config).await?
        };
        let target_ids: Vec<i64> = target_records.iter().map(|record| record.id).collect();
        let mut worked = false;
        for record in &target_records {
            if self.should_reconcile(record.id, target, ignore_next_check, now) {
                self.reconcile_with_runtime(record, target, now).await;
                worked = true;
            }
        }
        for state in states {
            if target_ids.contains(&state.downloader_id) {
                continue;
            }
            let record = self.downloaders.get_by_id(state.downloader_id).await?;
            if let Some(record) = record.as_ref() {
                if self.should_reconcile(record.id, Target::default(), ignore_next_check, now) {
                    self.reconcile_with_runtime(record, Target::default(), now)
                        .await;
                    worked = true;
                }
            } else {
                self.repo.delete_state(state.downloader_id).await?;
                worked = true;
            }
        }
        if worked || target.is_release() {
            self.refresh_has_states().await?;
        }
        Ok(())
    }

    async fn release_downloader_locked(
        &self,
        downloader_id: i64,
        now: Instant,
    ) -> Result<(), PlaybackThrottleError> {
        let Some(_state) = self.repo.get_state(downloader_id).await? else {
            return Ok(());
        };
        let record = self.downloaders.get_by_id(downloader_id).await?;
        if let Some(record) = record.as_ref() {
            self.reconcile_downloader(record, Target::default(), now, unix_now())
                .await?;
        } else {
            self.repo.delete_state(downloader_id).await?;
        }
        self.refresh_has_states().await?;
        Ok(())
    }

    async fn evaluate_locked(&self) -> Result<(), PlaybackThrottleError> {
        let now = Instant::now();
        let (config, has_states, manual_release) = {
            let runtime = self.runtime_lock();
            (
                runtime.config.clone().unwrap_or_default(),
                runtime.has_states,
                runtime.manual_release,
            )
        };
        if !config.enabled && !has_states {
            return Ok(());
        }
        if !config.enabled {
            {
                let mut runtime = self.runtime_lock();
                runtime.upload_cooldown.clear();
                runtime.download_cooldown.clear();
            }
            return self.scan(Target::default(), true, now).await;
        }

        let snapshots = self.sessions.snapshot();
        if manual_release {
            {
                let mut runtime = self.runtime_lock();
                runtime.upload_cooldown.clear();
                runtime.download_cooldown.clear();
                if snapshots.is_empty() {
                    runtime.manual_release = false;
                }
            }
            return self.scan(Target::default(), true, now).await;
        }

        let wan: Vec<&PlaybackSessionSnapshot> =
            snapshots.iter().filter(|session| !session.is_lan).collect();
        let lan: Vec<&PlaybackSessionSnapshot> =
            snapshots.iter().filter(|session| session.is_lan).collect();
        let upload_raw = if !wan.is_empty() && config.total_upload_kib > 0 {
            let bitrates: Vec<Option<u64>> =
                wan.iter().map(|session| session.bitrate_bps).collect();
            let reserved = wan_reserved_kib(&bitrates, config.wan_safety_factor);
            let kib = config
                .total_upload_kib
                .saturating_sub(reserved)
                .max(config.min_upload_floor_kib);
            Some(u64::try_from(kib).unwrap_or(0).saturating_mul(1024))
        } else {
            None
        };
        let download_raw = if !lan.is_empty() && config.lan_download_limit_kib > 0 {
            Some(
                u64::try_from(config.lan_download_limit_kib)
                    .unwrap_or(0)
                    .saturating_mul(1024),
            )
        } else {
            None
        };
        let cooldown = Duration::from_secs(u64::try_from(config.cooldown_secs).unwrap_or(45));
        let target = {
            let mut runtime = self.runtime_lock();
            let upload = runtime.upload_cooldown.desired(upload_raw, now, cooldown);
            let download = runtime
                .download_cooldown
                .desired(download_raw, now, cooldown);
            Target { upload, download }
        };
        // 空闲零开销：没有目标也没有账本时，不读数据库、不访问下载器。
        if target.is_release() && !has_states {
            return Ok(());
        }
        self.scan(target, false, now).await
    }

    async fn reconcile_downloader(
        &self,
        record: &DownloaderRecord,
        target: Target,
        _now: Instant,
        _now_unix: i64,
    ) -> Result<(), PlaybackThrottleError> {
        let driver = DownloaderDriver::from_record(self.http.clone(), record)
            .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        let snapshot = driver
            .transfer_snapshot()
            .await
            .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        let state = self.repo.get_state(record.id).await?;
        let (up_ledger, dl_ledger) = state.as_ref().map_or(
            (DirectionLedger::default(), DirectionLedger::default()),
            |state| {
                (
                    DirectionLedger {
                        baseline: baseline_update(
                            state.baseline_up_limit_bytes,
                            state.baseline_up_limit_enabled,
                        ),
                        target: state
                            .target_up_limit_bytes
                            .and_then(|value| u64::try_from(value).ok()),
                        applied: state
                            .applied_up_limit_bytes
                            .and_then(|value| u64::try_from(value).ok()),
                    },
                    DirectionLedger {
                        baseline: baseline_update(
                            state.baseline_dl_limit_bytes,
                            state.baseline_dl_limit_enabled,
                        ),
                        target: state
                            .target_dl_limit_bytes
                            .and_then(|value| u64::try_from(value).ok()),
                        applied: state
                            .applied_dl_limit_bytes
                            .and_then(|value| u64::try_from(value).ok()),
                    },
                )
            },
        );
        let up_desired = target.upload.map(|value| driver.quantize_limit(value));
        let dl_desired = target.download.map(|value| driver.quantize_limit(value));
        let up_plan = plan_direction(up_ledger, snapshot.regular.upload_update(), up_desired);
        let dl_plan = plan_direction(dl_ledger, snapshot.regular.download_update(), dl_desired);
        let intent = state_from_plans(record.id, up_plan.ledger, dl_plan.ledger);
        if state.as_ref() != Some(&intent) {
            self.repo.save_state(&intent).await?;
            self.runtime_lock().has_states = true;
        }
        let wrote_upload = up_plan.write.is_some();
        let wrote_download = dl_plan.write.is_some();
        if wrote_upload || wrote_download {
            driver
                .set_global_transfer_limits(up_plan.write, dl_plan.write)
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        }

        let mut final_state = intent;
        finalize_direction(
            &mut final_state.baseline_up_limit_bytes,
            &mut final_state.baseline_up_limit_enabled,
            &mut final_state.applied_up_limit_bytes,
            up_plan.ledger.target,
        );
        finalize_direction(
            &mut final_state.baseline_dl_limit_bytes,
            &mut final_state.baseline_dl_limit_enabled,
            &mut final_state.applied_dl_limit_bytes,
            dl_plan.ledger.target,
        );
        if final_state != state_from_plans(record.id, up_plan.ledger, dl_plan.ledger) {
            self.repo.save_state(&final_state).await?;
        }
        if !final_state.is_occupied() && self.repo.get_state(record.id).await?.is_some() {
            self.repo.delete_state(record.id).await?;
        }

        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(record.id).or_default();
        downloader.alt_speed_enabled = snapshot.alt_speed_enabled;
        update_direction_runtime(
            &mut downloader.upload,
            &snapshot,
            true,
            up_desired,
            wrote_upload,
            final_state.applied_up_limit_bytes,
        );
        update_direction_runtime(
            &mut downloader.download,
            &snapshot,
            false,
            dl_desired,
            wrote_download,
            final_state.applied_dl_limit_bytes,
        );
        Ok(())
    }

    async fn target_downloaders(
        &self,
        config: &PlaybackThrottleConfig,
    ) -> Result<Vec<DownloaderRecord>, PlaybackThrottleError> {
        let active = self.downloaders.list_active().await?;
        if config.downloader_ids.is_empty() {
            return Ok(active);
        }
        Ok(active
            .into_iter()
            .filter(|record| config.downloader_ids.contains(&record.id))
            .collect())
    }

    async fn preflight_targets(
        &self,
        downloader_ids: Option<Vec<i64>>,
    ) -> Result<Vec<DownloaderRecord>, PlaybackThrottleError> {
        if let Some(ids) = downloader_ids {
            if ids.len() > omni_storage::MAX_THROTTLE_DOWNLOADER_IDS {
                return Err(PlaybackThrottleError::InvalidInput {
                    field: "downloader_ids",
                    message: "too many downloader ids".to_owned(),
                });
            }
            let mut records = Vec::new();
            let mut seen = Vec::new();
            for id in ids {
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                let record =
                    self.downloaders.get_by_id(id).await?.ok_or_else(|| {
                        PlaybackThrottleError::NotFound(format!("downloader {id}"))
                    })?;
                records.push(record);
            }
            return Ok(records);
        }
        let config = self.repo.get_config().await?;
        self.target_downloaders(&config).await
    }

    async fn preflight_one(&self, record: &DownloaderRecord) -> PlaybackThrottlePreflightEntry {
        let mut entry = PlaybackThrottlePreflightEntry {
            downloader_id: record.id,
            name: record.name.clone(),
            kind: kind_label(record.kind),
            ok: false,
            error: None,
            bypass_risks: Vec::new(),
            download_limit_bytes: 0,
            download_limit_enabled: false,
            upload_limit_bytes: 0,
            upload_limit_enabled: false,
            utp_rate_limited: None,
            tcp_overhead_limited: None,
            alt_speed_enabled: None,
        };
        let driver = match DownloaderDriver::from_record(self.http.clone(), record) {
            Ok(driver) => driver,
            Err(_) => {
                entry.error = Some("preflight_failed");
                return entry;
            }
        };
        match driver.transfer_snapshot().await {
            Ok(snapshot) => {
                entry.ok = true;
                entry.bypass_risks = snapshot.bypass_risks;
                entry.download_limit_bytes = snapshot.regular.download_limit_bytes;
                entry.download_limit_enabled = snapshot.regular.download_limit_enabled;
                entry.upload_limit_bytes = snapshot.regular.upload_limit_bytes;
                entry.upload_limit_enabled = snapshot.regular.upload_limit_enabled;
                entry.utp_rate_limited = snapshot.utp_rate_limited;
                entry.tcp_overhead_limited = snapshot.tcp_overhead_limited;
                entry.alt_speed_enabled = snapshot.alt_speed_enabled;
                self.runtime_lock()
                    .downloaders
                    .entry(record.id)
                    .or_default()
                    .alt_speed_enabled = snapshot.alt_speed_enabled;
            }
            Err(_) => {
                entry.error = Some("preflight_failed");
            }
        }
        entry
    }

    async fn status_downloaders(
        &self,
        config: &PlaybackThrottleConfig,
        states: &[PlaybackThrottleState],
    ) -> Result<Vec<PlaybackThrottleDownloaderStatus>, PlaybackThrottleError> {
        let records = self.downloaders.list_all().await?;
        let state_by_id: HashMap<i64, PlaybackThrottleState> = states
            .iter()
            .cloned()
            .map(|state| (state.downloader_id, state))
            .collect();
        let mut ids: Vec<i64> = Vec::new();
        for record in &records {
            let targeted = record.is_active
                && (config.downloader_ids.is_empty() || config.downloader_ids.contains(&record.id));
            if targeted || state_by_id.contains_key(&record.id) {
                ids.push(record.id);
            }
        }
        let mut result = Vec::with_capacity(ids.len());
        let runtime = self.runtime_lock();
        for id in ids {
            let Some(record) = records.iter().find(|record| record.id == id) else {
                continue;
            };
            let state = state_by_id.get(&id);
            let downloader_runtime = runtime.downloaders.get(&id);
            result.push(PlaybackThrottleDownloaderStatus {
                downloader_id: record.id,
                name: record.name.clone(),
                kind: kind_label(record.kind),
                active: state.is_some(),
                upload: direction_status(
                    state.and_then(|state| state.baseline_up_limit_bytes),
                    state.and_then(|state| state.baseline_up_limit_enabled),
                    state.and_then(|state| state.applied_up_limit_bytes),
                    downloader_runtime.map(|runtime| &runtime.upload),
                ),
                download: direction_status(
                    state.and_then(|state| state.baseline_dl_limit_bytes),
                    state.and_then(|state| state.baseline_dl_limit_enabled),
                    state.and_then(|state| state.applied_dl_limit_bytes),
                    downloader_runtime.map(|runtime| &runtime.download),
                ),
                alt_speed_enabled: downloader_runtime.and_then(|runtime| runtime.alt_speed_enabled),
            });
        }
        Ok(result)
    }
}

fn baseline_update(bytes: Option<i64>, enabled: Option<bool>) -> Option<DirectionLimitUpdate> {
    Some(DirectionLimitUpdate {
        limit_bytes: u64::try_from(bytes?.max(0)).ok()?,
        enabled: enabled.unwrap_or(false),
    })
}

fn state_from_plans(
    downloader_id: i64,
    upload: DirectionLedger,
    download: DirectionLedger,
) -> PlaybackThrottleState {
    PlaybackThrottleState {
        downloader_id,
        baseline_up_limit_bytes: upload
            .baseline
            .map(|limit| i64::try_from(limit.limit_bytes).unwrap_or(i64::MAX)),
        baseline_up_limit_enabled: upload.baseline.map(|limit| limit.enabled),
        target_up_limit_bytes: upload
            .target
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
        applied_up_limit_bytes: upload
            .applied
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
        baseline_dl_limit_bytes: download
            .baseline
            .map(|limit| i64::try_from(limit.limit_bytes).unwrap_or(i64::MAX)),
        baseline_dl_limit_enabled: download.baseline.map(|limit| limit.enabled),
        target_dl_limit_bytes: download
            .target
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
        applied_dl_limit_bytes: download
            .applied
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
    }
}

fn finalize_direction(
    baseline_bytes: &mut Option<i64>,
    baseline_enabled: &mut Option<bool>,
    applied: &mut Option<i64>,
    desired: Option<u64>,
) {
    if let Some(value) = desired {
        *applied = Some(i64::try_from(value).unwrap_or(i64::MAX));
    } else {
        *applied = None;
        *baseline_bytes = None;
        *baseline_enabled = None;
    }
}

fn direction_status(
    baseline_limit_bytes: Option<i64>,
    baseline_limit_enabled: Option<bool>,
    applied_limit_bytes: Option<i64>,
    runtime: Option<&DirectionRuntime>,
) -> PlaybackThrottleDirectionStatus {
    PlaybackThrottleDirectionStatus {
        baseline_limit_bytes,
        baseline_limit_enabled,
        applied_limit_bytes,
        observed_bps: runtime.and_then(|runtime| runtime.observed_bps),
        verification_ok: runtime.and_then(|runtime| runtime.verification_ok),
        diagnostic: runtime.and_then(|runtime| runtime.diagnostic.clone()),
    }
}

fn update_direction_runtime(
    runtime: &mut DirectionRuntime,
    snapshot: &TransferSnapshot,
    is_upload: bool,
    desired: Option<u64>,
    wrote: bool,
    applied: Option<i64>,
) {
    let (speed, effective) = if is_upload {
        (
            snapshot.upload_speed_bps,
            snapshot.effective.upload_effective_bytes(),
        )
    } else {
        (
            snapshot.download_speed_bps,
            snapshot.effective.download_effective_bytes(),
        )
    };
    if desired.is_none() || wrote {
        runtime.observed_bps = None;
        runtime.verification_ok = None;
        runtime.diagnostic = None;
        return;
    }
    let Some(applied) = applied.and_then(|value| u64::try_from(value).ok()) else {
        return;
    };
    if applied == 0 {
        return;
    }
    runtime.observed_bps = Some(i64::try_from(speed).unwrap_or(i64::MAX));
    if snapshot.alt_speed_enabled == Some(true) {
        runtime.verification_ok = None;
        runtime.diagnostic = Some(QB_ALT_SPEED_ENABLED.to_owned());
        return;
    }
    let threshold =
        ((applied as f64) * VERIFICATION_TOLERANCE_FACTOR) as u64 + VERIFICATION_TOLERANCE_BYTES;
    let passed = speed <= threshold;
    runtime.verification_ok = Some(passed);
    runtime.diagnostic = if passed {
        None
    } else if snapshot
        .bypass_risks
        .iter()
        .any(|risk| risk == QB_UTP_RATE_NOT_LIMITED || risk == QB_TCP_OVERHEAD_NOT_LIMITED)
    {
        Some(DIAG_UTP_OR_OVERHEAD_BYPASS.to_owned())
    } else if effective != applied {
        Some(DIAG_EXTERNAL_LIMIT_OVERRIDDEN.to_owned())
    } else {
        Some(DIAG_THROUGHPUT_EXCEEDS_LIMIT.to_owned())
    };
}

fn kind_label(kind: DownloaderKind) -> &'static str {
    match kind {
        DownloaderKind::Qbittorrent => "qbittorrent",
        DownloaderKind::Transmission => "transmission",
    }
}

fn summarize_sessions(sessions: &[PlaybackSessionSnapshot]) -> (usize, usize, u64) {
    let mut wan = 0usize;
    let mut lan = 0usize;
    let mut total = 0u64;
    for session in sessions {
        if session.is_lan {
            lan += 1;
        } else {
            wan += 1;
            total = total.saturating_add(effective_bitrate(session.bitrate_bps));
        }
    }
    (wan, lan, total)
}

fn effective_bitrate(bitrate_bps: Option<u64>) -> u64 {
    bitrate_bps
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_WAN_BITRATE_BPS)
}

fn wan_reserved_kib(bitrates: &[Option<u64>], safety_factor: f64) -> i64 {
    let sum: u64 = bitrates
        .iter()
        .copied()
        .map(effective_bitrate)
        .fold(0u64, u64::saturating_add);
    (sum as f64 / 8192.0 * safety_factor).ceil() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(bytes: u64, enabled: bool) -> DirectionLimitUpdate {
        DirectionLimitUpdate {
            limit_bytes: bytes,
            enabled,
        }
    }

    #[test]
    fn plan_direction_table() {
        // (name, ledger, current, desired, expected baseline, expected target, expected write)
        let cases = [
            (
                "fresh lease",
                DirectionLedger::default(),
                limit(0, false),
                Some(8_739_840),
                Some(limit(0, false)),
                Some(8_739_840),
                Some(limit(8_739_840, true)),
            ),
            (
                "lower original is never raised",
                DirectionLedger::default(),
                limit(200_000, true),
                Some(8_739_840),
                Some(limit(200_000, true)),
                Some(200_000),
                None,
            ),
            (
                "disabled non-zero preset is enabled for target",
                DirectionLedger::default(),
                limit(500_000, false),
                Some(300_000),
                Some(limit(500_000, false)),
                Some(300_000),
                Some(limit(300_000, true)),
            ),
            (
                "already at target",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(8_739_840, true),
                Some(8_739_840),
                Some(limit(0, false)),
                Some(8_739_840),
                None,
            ),
            (
                "external higher value becomes new baseline",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(20_000_000, true),
                Some(8_739_840),
                Some(limit(20_000_000, true)),
                Some(8_739_840),
                Some(limit(8_739_840, true)),
            ),
            (
                "external lower value caps target",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(100_000, true),
                Some(8_739_840),
                Some(limit(100_000, true)),
                Some(100_000),
                None,
            ),
            (
                "release restores baseline",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(8_739_840, true),
                None,
                Some(limit(0, false)),
                None,
                Some(limit(0, false)),
            ),
            (
                "release restores disabled preset raw value",
                DirectionLedger {
                    baseline: Some(limit(500_000, false)),
                    target: Some(300_000),
                    applied: Some(300_000),
                },
                limit(300_000, true),
                None,
                Some(limit(500_000, false)),
                None,
                Some(limit(500_000, false)),
            ),
            (
                "release leaves external value untouched",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(20_000_000, true),
                None,
                Some(limit(0, false)),
                None,
                None,
            ),
            (
                "release with no ownership is no-op",
                DirectionLedger::default(),
                limit(0, false),
                None,
                None,
                None,
                None,
            ),
            (
                "crash after set before applied record still restores",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: None,
                },
                limit(8_739_840, true),
                None,
                Some(limit(0, false)),
                None,
                Some(limit(0, false)),
            ),
            (
                "crash before set leaves baseline untouched",
                DirectionLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: None,
                },
                limit(0, false),
                None,
                Some(limit(0, false)),
                None,
                None,
            ),
        ];
        for (name, ledger, current, desired, baseline, target, write) in cases {
            let plan = plan_direction(ledger, current, desired);
            assert_eq!(plan.ledger.baseline, baseline, "{name}: baseline");
            assert_eq!(plan.ledger.target, target, "{name}: target");
            assert_eq!(plan.write, write, "{name}: write");
        }
    }

    #[test]
    fn cooldown_holds_last_value_per_direction() {
        let now = Instant::now();
        let cooldown = Duration::from_secs(45);
        let mut value = Cooldown::default();
        assert_eq!(value.desired(Some(100), now, cooldown), Some(100));
        assert_eq!(
            value.desired(None, now + Duration::from_secs(44), cooldown),
            Some(100)
        );
        assert_eq!(
            value.desired(None, now + Duration::from_secs(46), cooldown),
            None
        );
    }

    #[test]
    fn reserved_kib_uses_safety_factor_and_fallback() {
        assert_eq!(wan_reserved_kib(&[Some(12_000_000)], 1.5), 2198);
        assert_eq!(wan_reserved_kib(&[None], 1.5), 2198);
        assert_eq!(
            wan_reserved_kib(&[Some(8_000_000), Some(4_000_000)], 1.5),
            2198
        );
        assert_eq!(wan_reserved_kib(&[Some(1)], 1.0), 1);
        assert_eq!(wan_reserved_kib(&[], 1.5), 0);
    }

    #[test]
    fn session_summary_uses_effective_wan_bitrate() {
        let sessions = vec![
            PlaybackSessionSnapshot {
                session_key: "a".to_owned(),
                client_ip: "8.8.8.8".parse().expect("ip"),
                is_lan: false,
                bitrate_bps: None,
            },
            PlaybackSessionSnapshot {
                session_key: "b".to_owned(),
                client_ip: "10.0.0.1".parse().expect("ip"),
                is_lan: true,
                bitrate_bps: None,
            },
            PlaybackSessionSnapshot {
                session_key: "c".to_owned(),
                client_ip: "8.8.4.4".parse().expect("ip"),
                is_lan: false,
                bitrate_bps: Some(5_000_000),
            },
        ];
        let (wan, lan, total) = summarize_sessions(&sessions);
        assert_eq!((wan, lan, total), (2, 1, 17_000_000));
    }
}
