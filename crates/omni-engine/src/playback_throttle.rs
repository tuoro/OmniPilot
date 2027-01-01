//! 可选（默认关闭）播放智能限速引擎。
//!
//! 四个限速通道共用纯函数 [`plan_direction`] 处理基线/目标/外部改动/恢复；一次对账
//! 只读一个 [`TransferSnapshot`]，同一快照用于限速、校验与预检；每下载器只有一个
//! `next_check_at`：目标变化立即对账，成功 5 秒后再查，失败按 5/10/20/40/60 秒退避。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use omni_clients::{
    DirectionSnapshot, DownloaderDriver, HttpClient, QB_TCP_OVERHEAD_NOT_LIMITED,
    QB_UTP_RATE_NOT_LIMITED, TransferSnapshot,
};
use omni_core::{PlaybackSessionSnapshot, PlaybackSessionTracker, SpeedLimit};
use omni_storage::{
    DownloaderKind, DownloaderPatch, DownloaderRecord, DownloaderRepo, PlaybackThrottleConfig,
    PlaybackThrottleConfigPatch, PlaybackThrottleRepo, PlaybackThrottleState, StorageError,
    ThrottleLedger,
};
use serde::Serialize;
use thiserror::Error;
use tokio::task::JoinHandle;
use url::Url;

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
/// 写入限速后隔几个复查周期才判断是否生效（默认 20 秒）：qBittorrent 报告的是
/// 平均速度，实际降速后还要十几秒才跟上。
const SETTLE_CHECKS: u32 = 4;
/// 诊断码：疑似 uTP/TCP 开销绕过。
pub const DIAG_UTP_OR_OVERHEAD_BYPASS: &str = "utp_or_overhead_bypass_suspected";
/// 诊断码：实际速度超过阈值。
pub const DIAG_THROUGHPUT_EXCEEDS_LIMIT: &str = "throughput_exceeds_limit";
/// 诊断码：下载器读取/写入失败。
pub const DIAG_CHECK_FAILED: &str = "check_failed";
/// 诊断码：用户在下载器里关掉了限速，等他重新打开。
pub const DIAG_LIMIT_DISABLED: &str = "limit_disabled";

/// 播放智能限速错误。
#[derive(Debug, Error)]
pub enum PlaybackThrottleError {
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 下载器不存在。
    #[error("not found: {0}")]
    NotFound(String),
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
#[derive(Debug, Clone, Default, Serialize)]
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

    /// 总额平均分给 `count` 台；每台至少 1 KiB，因为 0 在 qBittorrent 是不限速。
    fn split(self, count: usize) -> Self {
        let share = |total: u64| (total / count.max(1) as u64).max(1024);
        Self {
            upload: self.upload.map(share),
            download: self.download.map(share),
        }
    }
}

/// 纯函数规划结果：新账本与需要写入下载器的值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirectionPlan {
    ledger: ThrottleLedger,
    write: Option<SpeedLimit>,
}

/// 规范化基地址：解析成功用解析后的字符串，失败用原文，最后统一去掉末尾斜杠
/// 与 Transmission 完整 RPC 路径。
fn normalize_base_url(raw: &str) -> String {
    let parsed = Url::parse(raw).map_or_else(|_| raw.to_owned(), |url| url.to_string());
    let trimmed = parsed.trim_end_matches('/');
    trimmed
        .strip_suffix("/transmission/rpc")
        .unwrap_or(trimmed)
        .to_owned()
}

/// 下载器端点去重键：按类型 + 规范化基地址。
fn endpoint_key(record: &DownloaderRecord) -> (DownloaderKind, String) {
    (record.kind, normalize_base_url(&record.base_url))
}

/// 按补丁计算更新后的端点键（与 [`endpoint_key`] 共用同一套规范化）。
fn updated_endpoint(old: &DownloaderRecord, patch: &DownloaderPatch) -> (DownloaderKind, String) {
    let next_kind = patch.kind.unwrap_or(old.kind);
    let next_base_url = patch
        .base_url
        .as_deref()
        .map(str::trim)
        .unwrap_or(old.base_url.as_str());
    (next_kind, normalize_base_url(next_base_url))
}

/// 单通道纯函数：给定账本、当前限速、期望目标（已量化，None=放手）。
///
/// 常规/备用 × 上传/下载四个通道都走这里；`limit_cap` 区分不限速（None）与
/// Transmission 的“0 = 完全停止”（Some(0)），后者不会被抬高。
fn plan_direction(
    ledger: ThrottleLedger,
    current: SpeedLimit,
    desired: Option<u64>,
) -> DirectionPlan {
    // 归属只看数值：用户在 Transmission 里取消勾选后，数值仍是我们写的。
    let ours = ledger.target == Some(current.bytes) || ledger.applied == Some(current.bytes);
    // 我们写入时开关一定是开的，现在关着就是用户关的：放手，等他重新打开。和基线完全
    // 一样则是还没写成或下载器重启后回到原值，要重写；qBittorrent 没有开关，关着时数值是 0。
    let switched_off = ledger.target.is_some()
        && !current.enabled
        && current.bytes > 0
        && ledger.baseline != Some(current);
    if desired.is_some() && switched_off {
        return DirectionPlan {
            ledger: ThrottleLedger {
                // 目标刚变、还没写成时，以实际生效的那个值为准，之后才认得出来。
                target: if ours {
                    Some(current.bytes)
                } else {
                    ledger.target
                },
                ..ledger
            },
            write: None,
        };
    }
    let baseline = ledger.baseline.filter(|_| ours);
    let target = desired.map(|value| {
        baseline
            .unwrap_or(current)
            .limit_cap()
            .map_or(value, |limit| value.min(limit))
    });
    let next = target
        .map(|bytes| SpeedLimit {
            bytes,
            enabled: true,
        })
        .or(baseline.map(|baseline| SpeedLimit {
            enabled: baseline.enabled && current.enabled,
            ..baseline
        }));
    DirectionPlan {
        ledger: ThrottleLedger {
            baseline: baseline.or_else(|| target.map(|_| current)),
            target,
            applied: ours.then_some(current.bytes),
        },
        write: next.filter(|next| *next != current),
    }
}

/// 冷却：保持最后一次值；播放结束后才开始计到期时间，播放中到期时间为 `None`。
#[derive(Debug, Default)]
struct Cooldown {
    held: Option<(u64, Option<Instant>)>,
}

impl Cooldown {
    fn desired(&mut self, desired: Option<u64>, now: Instant, cooldown: Duration) -> Option<u64> {
        if let Some(value) = desired {
            self.held = Some((value, None));
            return Some(value);
        }
        let (value, expires_at) = self.held?;
        let expires_at = match expires_at {
            Some(at) => at,
            None => {
                let at = now + cooldown;
                self.held = Some((value, Some(at)));
                at
            }
        };
        (now < expires_at).then_some(value)
    }

    fn remaining(&self, now: Instant) -> Option<u64> {
        let (_, expires_at) = self.held?;
        let remaining = expires_at?.saturating_duration_since(now);
        (!remaining.is_zero()).then(|| remaining.as_secs().max(1))
    }

    fn clear(&mut self) {
        self.held = None;
    }
}

#[derive(Debug, Default)]
struct DirectionRuntime {
    observed_bps: Option<i64>,
    verification_ok: Option<bool>,
    diagnostic: Option<String>,
    settles_at: Option<Instant>,
}

impl DirectionRuntime {
    fn fail(&mut self) {
        self.observed_bps = None;
        self.verification_ok = None;
        self.diagnostic = Some(DIAG_CHECK_FAILED.to_owned());
    }
}

#[derive(Debug, Default)]
struct DownloaderRuntime {
    next_check_at: Option<Instant>,
    failure_streak: u32,
    last_target: Option<Target>,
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
    /// 构造服务（配置按需读入内存，不自动启动 ticker）。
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
                runtime: Mutex::new(Runtime {
                    has_states: true,
                    ..Runtime::default()
                }),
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

    /// 管理员手动一键解除全部限速；播放尚未结束时锁存到本轮播放全部结束。
    pub async fn restore_all(&self) -> Result<(), PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let has_sessions = !self.inner.sessions.snapshot().is_empty();
        {
            let mut runtime = self.inner.runtime_lock();
            runtime.manual_release = has_sessions;
        }
        self.inner.reset_schedule();
        self.inner.evaluate_locked().await
    }

    /// 删除下载器：同一把锁内先尽力释放再删除；失败只记 warn，不阻止删除。
    pub async fn delete_downloader(
        &self,
        downloader_id: i64,
    ) -> Result<bool, PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        self.inner
            .release_downloader_best_effort(downloader_id, "delete")
            .await;
        let removed = self.inner.downloaders.delete(downloader_id).await?;
        self.inner.forget_downloader(downloader_id);
        if let Err(error) = self.inner.refresh_has_states().await {
            tracing::warn!(
                downloader_id,
                "playback throttle state refresh after downloader delete failed: {error}"
            );
        }
        Ok(removed)
    }

    /// 更新下载器：地址或类型变化时，同一把锁内先按旧记录尽力放手再更新。放手失败只记
    /// warn（日志带原值）；类型变了或另一条记录已在新地址，更新时就在同一个事务里删掉账本
    /// （放手成功时本就已删），免得旧机器的原值按新类型恢复或写进那一台。其他字段不必
    /// 等锁；任何更新都清运行态，丢弃旧退避。
    pub async fn update_downloader(
        &self,
        downloader_id: i64,
        patch: &DownloaderPatch,
    ) -> Result<Option<DownloaderRecord>, PlaybackThrottleError> {
        let Some(old) = self.inner.downloaders.get_by_id(downloader_id).await? else {
            return Ok(None);
        };
        let next_endpoint = updated_endpoint(&old, patch);
        let endpoint_changed = next_endpoint != endpoint_key(&old);
        let _guard = if endpoint_changed {
            Some(self.inner.operation_lock.lock().await)
        } else {
            None
        };
        let mut clear_throttle_state = false;
        if endpoint_changed {
            let records = self.inner.downloaders.list_all().await?;
            clear_throttle_state = next_endpoint.0 != old.kind
                || records.iter().any(|record| {
                    record.id != downloader_id && endpoint_key(record) == next_endpoint
                });
            self.inner
                .release_downloader_best_effort(downloader_id, "update")
                .await;
        }
        let updated = self
            .inner
            .downloaders
            .update_clearing_throttle_state(downloader_id, patch, clear_throttle_state)
            .await?;
        self.inner.forget_downloader(downloader_id);
        Ok(updated)
    }

    /// 读取总览状态（不触发下载器网络调用）。
    pub async fn status(&self) -> Result<PlaybackThrottleStatus, PlaybackThrottleError> {
        let config = self.inner.config().await?;
        let (restore_pending_secs, snapshots) = {
            let runtime = self.inner.runtime_lock();
            let now = Instant::now();
            let pending = [
                runtime.upload_cooldown.remaining(now),
                runtime.download_cooldown.remaining(now),
            ]
            .into_iter()
            .flatten()
            .max();
            (pending, self.inner.sessions.snapshot())
        };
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
        self.inner.runtime_lock().config = Some(updated.clone());
        self.inner.reset_schedule();
        if let Err(error) = self.inner.evaluate_locked().await {
            tracing::debug!("playback throttle immediate evaluate failed: {error}");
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
        let futures = records
            .iter()
            .map(|record| self.inner.preflight_one(record));
        Ok(join_all(futures).await)
    }
}

impl Inner {
    fn runtime_lock(&self) -> MutexGuard<'_, Runtime> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn config(&self) -> Result<PlaybackThrottleConfig, PlaybackThrottleError> {
        let cached = {
            let runtime = self.runtime_lock();
            runtime.config.clone()
        };
        if let Some(config) = cached {
            return Ok(config);
        }
        let config = self.repo.get_config().await?;
        let mut runtime = self.runtime_lock();
        Ok(runtime.config.get_or_insert(config).clone())
    }

    /// 丢弃单个下载器的熔断、登录会话与运行态。
    fn forget_downloader(&self, downloader_id: i64) {
        self.http.evict_downloader(downloader_id);
        self.runtime_lock().downloaders.remove(&downloader_id);
    }

    /// 管理员操作后立即重试：清掉冷却、退避与全部下载器熔断（包括功能关闭时
    /// 预检连续失败打开的熔断），否则离线期间积累的失败会挡住这一次。
    fn reset_schedule(&self) {
        self.http.downloader_controls().clear();
        let mut runtime = self.runtime_lock();
        runtime.upload_cooldown.clear();
        runtime.download_cooldown.clear();
        runtime.downloaders.clear();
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

    fn should_reconcile(&self, downloader_id: i64, target: Target, now: Instant) -> bool {
        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(downloader_id).or_default();
        if downloader.last_target != Some(target) {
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
        finished: Instant,
        result: &Result<(), PlaybackThrottleError>,
    ) {
        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(downloader_id).or_default();
        match result {
            Ok(()) => {
                downloader.next_check_at = Some(finished + self.check_interval);
                downloader.failure_streak = 0;
            }
            Err(error) => {
                downloader.failure_streak = downloader.failure_streak.saturating_add(1);
                downloader.next_check_at =
                    Some(finished + self.backoff_delay(downloader.failure_streak));
                downloader.upload.fail();
                downloader.download.fail();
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

    async fn release_downloader_best_effort(&self, downloader_id: i64, action: &str) {
        let mut baselines = None;
        let result: Result<(), PlaybackThrottleError> = async {
            let record = self.downloaders.get_by_id(downloader_id).await?;
            let state = self.repo.get_state(downloader_id).await?;
            let (Some(record), Some(state)) = (record, state) else {
                return Ok(());
            };
            // 释放前淘汰熔断器状态，避免熔断打开时跳过唯一一次放手机会。
            self.http.evict_downloader(downloader_id);
            baselines = Some(state.ledgers.map(|ledger| ledger.baseline));
            self.reconcile_downloader(&record, Some(&state), Target::default())
                .await
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(
                downloader_id,
                ?baselines,
                "playback throttle release before downloader {action} failed: {error}"
            );
        }
    }

    async fn refresh_has_states(&self) -> Result<(), PlaybackThrottleError> {
        let has_states = !self.repo.list_states().await?.is_empty();
        self.runtime_lock().has_states = has_states;
        Ok(())
    }

    /// 唯一扫描入口：遍历全部下载器；启用且被配置选中的平分目标总额，否则放手。
    async fn scan(&self, total: Target, now: Instant) -> Result<(), PlaybackThrottleError> {
        let config = self.config().await?;
        let mut records = self.downloaders.list_all().await?;
        let states = self.repo.list_states().await?;
        let mut state_by_id: HashMap<i64, PlaybackThrottleState> = states
            .into_iter()
            .map(|state| (state.downloader_id, state))
            .collect();
        records.sort_by_key(|record| !state_by_id.contains_key(&record.id));
        let mut claimed: HashSet<(DownloaderKind, String)> = HashSet::new();
        let mut jobs: Vec<(DownloaderRecord, Option<PlaybackThrottleState>, bool)> = Vec::new();
        for record in records {
            let state = state_by_id.remove(&record.id);
            let limited = config.targets(&record) && !total.is_release();
            if (state.is_some() || limited) && claimed.insert(endpoint_key(&record)) {
                jobs.push((record, state, limited));
            }
        }
        let share = total.split(jobs.iter().filter(|(_, _, limited)| *limited).count());
        let futures = jobs.into_iter().filter_map(|(record, state, limited)| {
            let target = if limited { share } else { Target::default() };
            self.should_reconcile(record.id, target, now)
                .then_some(async move {
                    let result = self
                        .reconcile_downloader(&record, state.as_ref(), target)
                        .await;
                    let finished = Instant::now();
                    self.mark_reconcile_result(record.id, finished, &result);
                })
        });
        join_all(futures).await;
        self.refresh_has_states().await?;
        Ok(())
    }

    async fn evaluate_locked(&self) -> Result<(), PlaybackThrottleError> {
        let now = Instant::now();
        let config = self.config().await?;
        let snapshots = if config.enabled {
            self.sessions.snapshot()
        } else {
            Vec::new()
        };
        let (has_states, manual_release) = {
            let mut runtime = self.runtime_lock();
            if snapshots.is_empty() {
                runtime.manual_release = false;
            }
            (runtime.has_states, runtime.manual_release)
        };
        let target = if !config.enabled || manual_release {
            Target::default()
        } else {
            let (wan_sessions, lan_sessions, wan_total) = summarize_sessions(&snapshots);
            let upload_raw = if wan_sessions > 0 && config.total_upload_kib > 0 {
                let reserved = wan_reserved_kib(wan_total, config.wan_safety_factor);
                let kib = config
                    .total_upload_kib
                    .saturating_sub(reserved)
                    .max(config.min_upload_floor_kib);
                Some(u64::try_from(kib).unwrap_or(0).saturating_mul(1024))
            } else {
                None
            };
            let download_raw = if lan_sessions > 0 && config.lan_download_limit_kib > 0 {
                Some(
                    u64::try_from(config.lan_download_limit_kib)
                        .unwrap_or(0)
                        .saturating_mul(1024),
                )
            } else {
                None
            };
            let cooldown = Duration::from_secs(u64::try_from(config.cooldown_secs).unwrap_or(45));
            let mut runtime = self.runtime_lock();
            let upload = runtime.upload_cooldown.desired(upload_raw, now, cooldown);
            let download = runtime
                .download_cooldown
                .desired(download_raw, now, cooldown);
            Target { upload, download }
        };
        if target.is_release() && !has_states {
            return Ok(());
        }
        self.scan(target, now).await
    }

    async fn reconcile_downloader(
        &self,
        record: &DownloaderRecord,
        state: Option<&PlaybackThrottleState>,
        target: Target,
    ) -> Result<(), PlaybackThrottleError> {
        let driver = DownloaderDriver::from_record(self.http.clone(), record)
            .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        let snapshot = driver
            .transfer_snapshot()
            .await
            .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        let up_desired = target.upload.map(|value| driver.quantize_limit(value));
        let dl_desired = target.download.map(|value| driver.quantize_limit(value));
        let current = [
            snapshot.upload.regular,
            snapshot.download.regular,
            snapshot.upload.alt,
            snapshot.download.alt,
        ];
        let desired = [up_desired, dl_desired, up_desired, dl_desired];
        let old = state.map_or([ThrottleLedger::default(); 4], |state| state.ledgers);
        let mut intent = PlaybackThrottleState::new(record.id);
        let mut writes = [None; 4];
        for (index, ((ledger, current), desired)) in
            old.into_iter().zip(current).zip(desired).enumerate()
        {
            let plan = plan_direction(ledger, current, desired);
            intent.ledgers[index] = plan.ledger;
            writes[index] = plan.write;
        }
        let wrote_upload = writes[0].is_some() || writes[2].is_some();
        let wrote_download = writes[1].is_some() || writes[3].is_some();
        let has_write = wrote_upload || wrote_download;
        let mut final_state = intent.clone();
        final_state.ledgers = intent.ledgers.map(ThrottleLedger::confirmed);
        if has_write {
            if state != Some(&intent) {
                self.repo.save_state(&intent).await?;
                self.runtime_lock().has_states = true;
            }
            driver
                .set_global_transfer_limits(writes)
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        }
        let stored = if has_write { Some(&intent) } else { state };
        if final_state.is_occupied() {
            if stored != Some(&final_state) {
                self.repo.save_state(&final_state).await?;
                self.runtime_lock().has_states = true;
            }
        } else if stored.is_some() {
            self.repo.delete_state(record.id).await?;
        }
        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(record.id).or_default();
        let settle = self.check_interval * SETTLE_CHECKS;
        update_direction_runtime(
            &mut downloader.upload,
            &snapshot.upload,
            &snapshot,
            up_desired,
            wrote_upload,
            final_state.ledgers[0]
                .applied
                .max(final_state.ledgers[2].applied),
            settle,
        );
        update_direction_runtime(
            &mut downloader.download,
            &snapshot.download,
            &snapshot,
            dl_desired,
            wrote_download,
            final_state.ledgers[1]
                .applied
                .max(final_state.ledgers[3].applied),
            settle,
        );
        Ok(())
    }

    async fn target_downloaders(
        &self,
        config: &PlaybackThrottleConfig,
    ) -> Result<Vec<DownloaderRecord>, PlaybackThrottleError> {
        Ok(self
            .downloaders
            .list_all()
            .await?
            .into_iter()
            .filter(|record| config.targets(record))
            .collect())
    }

    async fn preflight_targets(
        &self,
        downloader_ids: Option<Vec<i64>>,
    ) -> Result<Vec<DownloaderRecord>, PlaybackThrottleError> {
        if let Some(ids) = downloader_ids.filter(|ids| !ids.is_empty()) {
            let mut records = Vec::with_capacity(ids.len());
            for id in ids {
                let record =
                    self.downloaders.get_by_id(id).await?.ok_or_else(|| {
                        PlaybackThrottleError::NotFound(format!("downloader {id}"))
                    })?;
                records.push(record);
            }
            return Ok(records);
        }
        let config = self.config().await?;
        self.target_downloaders(&config).await
    }

    async fn preflight_one(&self, record: &DownloaderRecord) -> PlaybackThrottlePreflightEntry {
        let mut entry = PlaybackThrottlePreflightEntry {
            downloader_id: record.id,
            name: record.name.clone(),
            kind: record.kind.as_str(),
            ..PlaybackThrottlePreflightEntry::default()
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
                entry.download_limit_bytes = snapshot.download.regular.bytes;
                entry.download_limit_enabled = snapshot.download.regular.enabled;
                entry.upload_limit_bytes = snapshot.upload.regular.bytes;
                entry.upload_limit_enabled = snapshot.upload.regular.enabled;
                entry.utp_rate_limited = snapshot.utp_rate_limited;
                entry.tcp_overhead_limited = snapshot.tcp_overhead_limited;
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
        let state_by_id: HashMap<i64, &PlaybackThrottleState> = states
            .iter()
            .map(|state| (state.downloader_id, state))
            .collect();
        let runtime = self.runtime_lock();
        let mut result = Vec::new();
        for record in records {
            let state = state_by_id.get(&record.id).copied();
            if !config.targets(&record) && state.is_none() {
                continue;
            }
            let downloader_runtime = runtime.downloaders.get(&record.id);
            result.push(PlaybackThrottleDownloaderStatus {
                downloader_id: record.id,
                name: record.name.clone(),
                kind: record.kind.as_str(),
                active: state.is_some(),
                upload: direction_status(
                    state.map(|state| &state.ledgers[0]),
                    downloader_runtime.map(|runtime| &runtime.upload),
                ),
                download: direction_status(
                    state.map(|state| &state.ledgers[1]),
                    downloader_runtime.map(|runtime| &runtime.download),
                ),
            });
        }
        Ok(result)
    }
}

fn direction_status(
    ledger: Option<&ThrottleLedger>,
    runtime: Option<&DirectionRuntime>,
) -> PlaybackThrottleDirectionStatus {
    PlaybackThrottleDirectionStatus {
        baseline_limit_bytes: ledger
            .and_then(|ledger| ledger.baseline)
            .map(|limit| i64::try_from(limit.bytes).unwrap_or(i64::MAX)),
        baseline_limit_enabled: ledger
            .and_then(|ledger| ledger.baseline)
            .map(|limit| limit.enabled),
        applied_limit_bytes: ledger
            .and_then(|ledger| ledger.applied)
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
        observed_bps: runtime.and_then(|runtime| runtime.observed_bps),
        verification_ok: runtime.and_then(|runtime| runtime.verification_ok),
        diagnostic: runtime.and_then(|runtime| runtime.diagnostic.clone()),
    }
}

fn update_direction_runtime(
    runtime: &mut DirectionRuntime,
    direction: &DirectionSnapshot,
    snapshot: &TransferSnapshot,
    desired: Option<u64>,
    wrote: bool,
    applied: Option<u64>,
    settle: Duration,
) {
    let now = Instant::now();
    if desired.is_none() || wrote {
        *runtime = DirectionRuntime {
            settles_at: wrote.then(|| now + settle),
            ..DirectionRuntime::default()
        };
        return;
    }
    if !direction.regular.enabled {
        *runtime = DirectionRuntime {
            diagnostic: Some(DIAG_LIMIT_DISABLED.to_owned()),
            ..DirectionRuntime::default()
        };
        return;
    }
    let Some(applied) = applied else {
        return;
    };
    if applied == 0 {
        return;
    }
    runtime.observed_bps = Some(i64::try_from(direction.speed_bps).unwrap_or(i64::MAX));
    runtime.verification_ok = None;
    runtime.diagnostic = None;
    if runtime.settles_at.is_some_and(|at| now < at) {
        return;
    }
    let threshold =
        ((applied as f64) * VERIFICATION_TOLERANCE_FACTOR) as u64 + VERIFICATION_TOLERANCE_BYTES;
    let passed = direction.speed_bps <= threshold;
    runtime.verification_ok = Some(passed);
    runtime.diagnostic = if passed {
        None
    } else if snapshot
        .bypass_risks
        .iter()
        .any(|risk| risk == QB_UTP_RATE_NOT_LIMITED || risk == QB_TCP_OVERHEAD_NOT_LIMITED)
    {
        Some(DIAG_UTP_OR_OVERHEAD_BYPASS.to_owned())
    } else {
        Some(DIAG_THROUGHPUT_EXCEEDS_LIMIT.to_owned())
    };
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

fn wan_reserved_kib(total_bps: u64, safety_factor: f64) -> i64 {
    (total_bps as f64 / 8192.0 * safety_factor).ceil() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(bytes: u64, enabled: bool) -> SpeedLimit {
        SpeedLimit { bytes, enabled }
    }

    #[test]
    fn plan_direction_table() {
        const T: u64 = 8_739_840;
        let cases = [
            (
                "fresh lease",
                ThrottleLedger::default(),
                limit(0, false),
                Some(8_739_840),
                Some(limit(0, false)),
                Some(8_739_840),
                Some(limit(8_739_840, true)),
                None,
            ),
            (
                "lower original is never raised",
                ThrottleLedger::default(),
                limit(200_000, true),
                Some(8_739_840),
                Some(limit(200_000, true)),
                Some(200_000),
                None,
                None,
            ),
            (
                "disabled non-zero preset is enabled for target",
                ThrottleLedger::default(),
                limit(500_000, false),
                Some(300_000),
                Some(limit(500_000, false)),
                Some(300_000),
                Some(limit(300_000, true)),
                None,
            ),
            (
                "already at target",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(8_739_840, true),
                Some(8_739_840),
                Some(limit(0, false)),
                Some(8_739_840),
                None,
                Some(8_739_840),
            ),
            (
                "external higher value becomes new baseline",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(20_000_000, true),
                Some(8_739_840),
                Some(limit(20_000_000, true)),
                Some(8_739_840),
                Some(limit(8_739_840, true)),
                None,
            ),
            (
                "external lower value caps target",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(100_000, true),
                Some(8_739_840),
                Some(limit(100_000, true)),
                Some(100_000),
                None,
                None,
            ),
            (
                "release restores baseline",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(8_739_840, true),
                None,
                Some(limit(0, false)),
                None,
                Some(limit(0, false)),
                Some(8_739_840),
            ),
            (
                "release restores disabled preset raw value",
                ThrottleLedger {
                    baseline: Some(limit(500_000, false)),
                    target: Some(300_000),
                    applied: Some(300_000),
                },
                limit(300_000, true),
                None,
                Some(limit(500_000, false)),
                None,
                Some(limit(500_000, false)),
                Some(300_000),
            ),
            (
                "release leaves external value untouched",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: Some(8_739_840),
                },
                limit(20_000_000, true),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "release with no ownership is no-op",
                ThrottleLedger::default(),
                limit(0, false),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "crash after set before applied record still restores",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(8_739_840),
                    applied: None,
                },
                limit(8_739_840, true),
                None,
                Some(limit(0, false)),
                None,
                Some(limit(0, false)),
                Some(8_739_840),
            ),
            (
                "crash before set leaves baseline untouched",
                ThrottleLedger::default(),
                limit(0, false),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "pending write with original off value equal to target retries",
                ThrottleLedger {
                    baseline: Some(limit(T, false)),
                    target: Some(T),
                    applied: None,
                },
                limit(T, false),
                Some(T),
                Some(limit(T, false)),
                Some(T),
                Some(limit(T, true)),
                Some(T),
            ),
            (
                "pending write with original off value different retries",
                ThrottleLedger {
                    baseline: Some(limit(100_000, false)),
                    target: Some(T),
                    applied: None,
                },
                limit(100_000, false),
                Some(T),
                Some(limit(100_000, false)),
                Some(T),
                Some(limit(T, true)),
                None,
            ),
            (
                "pending write with original switch on retries",
                ThrottleLedger {
                    baseline: Some(limit(20_000_000, true)),
                    target: Some(T),
                    applied: None,
                },
                limit(20_000_000, true),
                Some(T),
                Some(limit(20_000_000, true)),
                Some(T),
                Some(limit(T, true)),
                None,
            ),
            (
                "response lost with switch on confirms applied without write",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: None,
                },
                limit(T, true),
                Some(T),
                Some(limit(0, false)),
                Some(T),
                None,
                Some(T),
            ),
            (
                "response lost then user turns switch off holds ledger",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: None,
                },
                limit(T, false),
                Some(T),
                Some(limit(0, false)),
                Some(T),
                None,
                None,
            ),
            (
                "qbittorrent set to unlimited becomes new baseline",
                ThrottleLedger {
                    baseline: Some(limit(100_000_000, true)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(0, false),
                Some(T),
                Some(limit(0, false)),
                Some(T),
                Some(limit(T, true)),
                None,
            ),
            (
                "client restarted with original values is limited again",
                ThrottleLedger {
                    baseline: Some(limit(100_000, false)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(100_000, false),
                Some(T),
                Some(limit(100_000, false)),
                Some(T),
                Some(limit(T, true)),
                None,
            ),
            (
                "applied value match keeps ownership after target change",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T + 1024),
                    applied: Some(T),
                },
                limit(T, true),
                Some(T + 1024),
                Some(limit(0, false)),
                Some(T + 1024),
                Some(limit(T + 1024, true)),
                Some(T),
            ),
            (
                "applied value match with switch off holds after target change",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T + 1024),
                    applied: Some(T),
                },
                limit(T, false),
                Some(T + 1024),
                Some(limit(0, false)),
                Some(T),
                None,
                Some(T),
            ),
            (
                "user turns switch off holds ledger",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(T, false),
                Some(T),
                Some(limit(0, false)),
                Some(T),
                None,
                Some(T),
            ),
            (
                "user turns switch off and changes value still holds",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(2_000_000, false),
                Some(T),
                Some(limit(0, false)),
                Some(T),
                None,
                Some(T),
            ),
            (
                "user re-enables resumes original baseline",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(T, true),
                Some(T),
                Some(limit(0, false)),
                Some(T),
                None,
                Some(T),
            ),
            (
                "user re-enables with changed value adopts new baseline",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(20_000_000, true),
                Some(T),
                Some(limit(20_000_000, true)),
                Some(T),
                Some(limit(T, true)),
                None,
            ),
            (
                "release while switch off restores baseline bytes and keeps switch off",
                ThrottleLedger {
                    baseline: Some(limit(100_000, true)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(T, false),
                None,
                Some(limit(100_000, true)),
                None,
                Some(limit(100_000, false)),
                Some(T),
            ),
            (
                "release leaves value changed while switched off untouched",
                ThrottleLedger {
                    baseline: Some(limit(0, false)),
                    target: Some(T),
                    applied: Some(T),
                },
                limit(2_000_000, false),
                None,
                None,
                None,
                None,
                None,
            ),
            (
                "release after pending write with switch off writes nothing",
                ThrottleLedger {
                    baseline: Some(limit(T, false)),
                    target: Some(T),
                    applied: None,
                },
                limit(T, false),
                None,
                Some(limit(T, false)),
                None,
                None,
                Some(T),
            ),
        ];
        for (name, ledger, current, desired, baseline, target, write, applied) in cases {
            let plan = plan_direction(ledger, current, desired);
            assert_eq!(plan.ledger.baseline, baseline, "{name}: baseline");
            assert_eq!(plan.ledger.target, target, "{name}: target");
            assert_eq!(plan.write, write, "{name}: write");
            assert_eq!(plan.ledger.applied, applied, "{name}: applied");
        }
    }

    #[test]
    fn cooldown_holds_last_value_and_counts_down_only_after_playback_ends() {
        let now = Instant::now();
        let cooldown = Duration::from_secs(45);
        let mut value = Cooldown::default();
        assert_eq!(value.desired(Some(100), now, cooldown), Some(100));
        assert_eq!(
            value.remaining(now + Duration::from_secs(30)),
            None,
            "playing must not report a restore countdown"
        );
        assert_eq!(
            value.desired(Some(100), now + Duration::from_secs(30), cooldown),
            Some(100)
        );
        let ended = now + Duration::from_secs(44);
        assert_eq!(value.desired(None, ended, cooldown), Some(100));
        assert_eq!(value.remaining(ended), Some(45));
        assert_eq!(
            value.desired(None, ended + Duration::from_secs(44), cooldown),
            Some(100)
        );
        assert_eq!(
            value.desired(None, ended + Duration::from_secs(46), cooldown),
            None
        );
        assert_eq!(value.remaining(ended + Duration::from_secs(46)), None);
    }

    #[test]
    fn reserved_kib_uses_safety_factor_and_fallback() {
        assert_eq!(wan_reserved_kib(12_000_000, 1.5), 2198);
        assert_eq!(wan_reserved_kib(12_000_000, 1.5), 2198);
        assert_eq!(wan_reserved_kib(1, 1.0), 1);
        assert_eq!(wan_reserved_kib(0, 1.5), 0);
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
