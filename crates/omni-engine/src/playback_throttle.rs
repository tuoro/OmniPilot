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
    ClientError, DirectionSnapshot, DownloaderDriver, HttpClient, QB_TCP_OVERHEAD_NOT_LIMITED,
    QB_UTP_RATE_NOT_LIMITED, TransferSnapshot, normalize_downloader_endpoint,
};
use omni_core::{PlaybackSessionTracker, SpeedLimit};
use omni_storage::{
    DownloaderKind, DownloaderPatch, DownloaderRecord, DownloaderRepo, MAX_THROTTLE_WRITTEN,
    PlaybackThrottleConfig, PlaybackThrottleConfigPatch, PlaybackThrottleRepo,
    PlaybackThrottleState, StorageError, ThrottleLedger,
};
use serde::Serialize;
use thiserror::Error;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 单路未知码率 WAN 会话的兜底码率（12 Mbps）。
const DEFAULT_WAN_BITRATE_BPS: u64 = 12_000_000;
/// 实效校验容差（64 KiB/s）。
const VERIFICATION_TOLERANCE_BYTES: u64 = 65_536;
/// 实效校验倍率容差（1.25x）。
const VERIFICATION_TOLERANCE_FACTOR: f64 = 1.25;
/// 默认后台 tick 间隔。
const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(1);
/// 正常停机时尽力还原限速的最长等待时间。
const SHUTDOWN_RESTORE_TIMEOUT: Duration = Duration::from_secs(5);
/// 默认成功对账后的复查间隔（5 秒）。
const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// 写入限速后隔几个复查周期才判断是否生效（默认 20 秒）：qBittorrent 报告的是
/// 平均速度，实际降速后还要十几秒才跟上。
const SETTLE_CHECKS: u32 = 4;
/// 诊断码：疑似 uTP/TCP 开销绕过。
const DIAG_UTP_OR_OVERHEAD_BYPASS: &str = "utp_or_overhead_bypass_suspected";
/// 诊断码：实际速度超过阈值。
const DIAG_THROUGHPUT_EXCEEDS_LIMIT: &str = "throughput_exceeds_limit";
/// 诊断码：下载器读取/写入失败。
const DIAG_CHECK_FAILED: &str = "check_failed";
/// 诊断码：下载器登录被拒绝（账号密码错误或来源 IP 被封禁）。
const DIAG_LOGIN_REJECTED: &str = "login_rejected";
/// 诊断码：用户在下载器里关掉了限速，等他重新打开。
const DIAG_LIMIT_DISABLED: &str = "limit_disabled";

/// 播放智能限速错误。
#[derive(Debug, Error)]
pub enum PlaybackThrottleError {
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 下载器不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 服务正在停止，操作被中断。
    #[error("service is shutting down")]
    ShuttingDown,
}

/// 一台下载器对账失败：只影响它自己的诊断和退避，不往外传。
#[derive(Debug, Error)]
enum ReconcileError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Downloader(#[from] ClientError),
}

/// 单个方向的运行状态视图。
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackThrottleDirectionStatus {
    /// 用户原始限速（字节/秒；禁用时也可能非零）。
    pub baseline_limit_bytes: Option<i64>,
    /// 用户原始限速是否启用。
    pub baseline_limit_enabled: Option<bool>,
    /// 当前生效的限速上限（字节/秒）；用户原有更低的限速时就是原值。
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
    /// 账本还在：正在限速，或刚写完原值、等下一次检查确认。是否在限速看 `applied_limit_bytes`。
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
    /// 失败时的安全错误码（`preflight_failed` / `login_rejected`）。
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
#[derive(Debug, Clone, PartialEq, Eq)]
struct DirectionPlan {
    ledger: ThrottleLedger,
    write: Option<SpeedLimit>,
}

/// 下载器端点去重键：按类型 + 规范化基地址。
fn endpoint_key(record: &DownloaderRecord) -> (DownloaderKind, String) {
    (
        record.kind,
        normalize_downloader_endpoint(record.kind, &record.base_url),
    )
}

/// 按补丁计算更新后的端点键（与 [`endpoint_key`] 共用同一套规范化
/// 规则：同一类型的基地址末尾斜杠不影响比较）。
fn updated_endpoint(
    record: &DownloaderRecord,
    patch: &DownloaderPatch,
) -> (DownloaderKind, String) {
    let next_kind = patch.kind.unwrap_or(record.kind);
    let next_base_url = patch
        .base_url
        .as_deref()
        .map(str::trim)
        .unwrap_or(record.base_url.as_str());
    (
        next_kind,
        normalize_downloader_endpoint(next_kind, next_base_url),
    )
}

/// 把目标放到 `written` 末尾，最多保留 [`MAX_THROTTLE_WRITTEN`] 个。
fn remember_written(written: &mut Vec<u64>, target: u64) {
    if written.last() == Some(&target) {
        return;
    }
    written.retain(|value| *value != target);
    written.push(target);
    if written.len() > MAX_THROTTLE_WRITTEN {
        let excess = written.len() - MAX_THROTTLE_WRITTEN;
        written.drain(..excess);
    }
}

/// 单通道纯函数：给定账本、当前限速、期望目标（已量化，None=放手）。
///
/// 常规/备用 × 上传/下载四个通道都走这里；`limit_cap` 区分不限速（None）与
/// Transmission 的“0 = 完全停止”（Some(0)），后者不会被抬高。
fn plan_direction(
    ledger: ThrottleLedger,
    current: SpeedLimit,
    desired: Option<u64>,
    confirm: bool,
) -> DirectionPlan {
    let ours = ledger.written.contains(&current.bytes);
    let Some(desired) = desired else {
        let write = ledger
            .baseline
            .filter(|_| ours)
            .map(|baseline| SpeedLimit {
                bytes: baseline.bytes,
                enabled: baseline.enabled && current.enabled,
            })
            .filter(|next| *next != current);
        // 写成功不算还原完：下载器可能还没落盘就重启，读回旧限速。只有定时检查
        // 能把读回值当作确认；主动释放、配置保存和停机只写不删。
        return DirectionPlan {
            ledger: if confirm {
                write.map_or_else(ThrottleLedger::default, |_| ledger)
            } else {
                ledger
            },
            write,
        };
    };
    // 我们写入时开关一定是开的，现在关着且不是基线，就是用户关的：放手。
    if !current.enabled && ledger.baseline.is_some_and(|baseline| baseline != current) {
        return DirectionPlan {
            ledger,
            write: None,
        };
    }
    // 读到原值也要留着写过的数值：还原还没确认就又开始播放时，下载器仍可能读回旧限速。
    let (baseline, mut written) = if ours || ledger.baseline == Some(current) {
        (ledger.baseline.unwrap_or(current), ledger.written)
    } else {
        (current, Vec::new())
    };
    let target = baseline
        .limit_cap()
        .map_or(desired, |limit| desired.min(limit));
    remember_written(&mut written, target);
    let next = SpeedLimit {
        bytes: target,
        enabled: true,
    };
    DirectionPlan {
        ledger: ThrottleLedger {
            baseline: Some(baseline),
            written,
        },
        write: (next != current).then_some(next),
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
    applied_limit: Option<Option<u64>>,
}

impl DirectionRuntime {
    fn fail(&mut self, diagnostic: &str) {
        self.observed_bps = None;
        self.verification_ok = None;
        self.diagnostic = Some(diagnostic.to_owned());
    }
}

#[derive(Debug, Default)]
struct DownloaderRuntime {
    alt_speed_enabled: bool,
    next_check_at: Option<Instant>,
    failure_streak: u32,
    last_target: Option<Target>,
    upload: DirectionRuntime,
    download: DirectionRuntime,
}

impl DownloaderRuntime {
    /// 记下一次对账的结果，定下一次检查的时间：成功按间隔，连续失败逐步拉长。
    fn record_result(
        &mut self,
        downloader_id: i64,
        check_interval: Duration,
        result: &Result<(), ReconcileError>,
        now: Instant,
    ) {
        let Err(error) = result else {
            self.next_check_at = Some(now + check_interval);
            self.failure_streak = 0;
            return;
        };
        self.failure_streak = self.failure_streak.saturating_add(1);
        let multiplier = match self.failure_streak {
            0 | 1 => 1,
            2 => 2,
            3 => 4,
            4 => 8,
            _ => 12,
        };
        self.next_check_at = Some(now + check_interval.saturating_mul(multiplier));
        let diagnostic = if matches!(
            error,
            ReconcileError::Downloader(ClientError::AuthRejected(_))
        ) {
            DIAG_LOGIN_REJECTED
        } else {
            DIAG_CHECK_FAILED
        };
        self.upload.fail(diagnostic);
        self.download.fail(diagnostic);
        if self.failure_streak == 1 {
            tracing::warn!(
                downloader_id,
                "playback throttle downloader failed: {error}"
            );
        } else {
            tracing::debug!(
                downloader_id,
                failure_streak = self.failure_streak,
                "playback throttle downloader still failing: {error}"
            );
        }
    }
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
    shutdown: CancellationToken,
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
                shutdown: CancellationToken::new(),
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
                match inner.tick().await {
                    Ok(()) => {}
                    Err(PlaybackThrottleError::ShuttingDown) => break,
                    Err(error) => tracing::debug!("playback throttle tick failed: {error}"),
                }
            }
        });
        runtime.ticker = Some(handle);
    }

    /// 执行一次完整评估（由后台 ticker、配置变更或测试直接触发）。
    pub async fn tick(&self) -> Result<(), PlaybackThrottleError> {
        self.inner.tick().await
    }

    /// 正常停机：尽力还原限速，账本总是留到下次启动再确认：被打断的写入可能还在路上。
    pub async fn shutdown(&self) {
        // 先打断其他操作：它们可能正占着锁等一台离线的下载器，也可能在还原之后再限一次。
        self.inner.shutdown.cancel();
        match tokio::time::timeout(SHUTDOWN_RESTORE_TIMEOUT, async {
            let _guard = self.inner.operation_lock.lock().await;
            self.inner.restore_locked().await
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!("playback throttle restore on shutdown failed: {error}");
            }
            Err(_) => tracing::warn!("playback throttle restore on shutdown timed out"),
        }
    }

    /// 管理员手动一键解除全部限速；播放尚未结束时锁存到本轮播放全部结束。
    pub async fn restore_all(&self) -> Result<(), PlaybackThrottleError> {
        self.inner.with_lock(self.inner.restore_locked()).await
    }

    /// 删除下载器：同一把锁内先尽力释放再删除；失败只记 warn，不阻止删除。
    pub async fn delete_downloader(
        &self,
        downloader_id: i64,
    ) -> Result<bool, PlaybackThrottleError> {
        self.inner
            .with_lock(async {
                // 旧记录读不出来也照删；下面放手时会再读一次并记 warn。
                let old = self.inner.downloaders.get_by_id(downloader_id).await;
                self.inner
                    .release_downloader_best_effort(downloader_id, "delete")
                    .await;
                let result = self.inner.downloaders.delete(downloader_id).await;
                self.inner.clear_runtime(downloader_id);
                let removed = result?;
                if let Ok(Some(old)) = &old {
                    self.inner.http.downloader_controls().evict(old);
                }
                if let Err(error) = self.inner.refresh_has_states().await {
                    tracing::warn!(
                        downloader_id,
                        "playback throttle state refresh after downloader delete failed: {error}"
                    );
                }
                Ok(removed)
            })
            .await
    }

    /// 更新下载器：地址或类型变化时，同一把锁内先按旧记录尽力放手再更新。放手失败只记
    /// warn（日志带原值）；放手成功、类型变了或另一条记录已在新地址且有账本，更新时就
    /// 在同一个事务里删掉账本，免得旧机器的原值按新类型恢复或写进那一台。其他字段不必等锁；
    /// 任何更新都清运行态，丢弃旧退避。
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
        let update = async {
            let mut clear_throttle_state = false;
            if endpoint_changed {
                clear_throttle_state = next_endpoint.0 != old.kind;
                for record in self.inner.downloaders.list_all().await? {
                    if record.id != downloader_id && endpoint_key(&record) == next_endpoint {
                        clear_throttle_state |= self.inner.repo.has_state(record.id).await?;
                    }
                }
                clear_throttle_state |= self
                    .inner
                    .release_downloader_best_effort(downloader_id, "update")
                    .await;
            }
            let result = self
                .inner
                .downloaders
                .update(downloader_id, patch, clear_throttle_state)
                .await;
            self.inner.clear_runtime(downloader_id);
            let updated = result?;
            if let Some(updated) = &updated {
                // 新的也清：改回用过的地址时，那里可能还留着旧请求晚到的“被拒绝”。
                let controls = self.inner.http.downloader_controls();
                controls.evict(&old);
                controls.evict(updated);
            }
            Ok(updated)
        };
        if endpoint_changed {
            self.inner.with_lock(update).await
        } else {
            update.await
        }
    }

    /// 读取总览状态（不触发下载器网络调用）。
    pub async fn status(&self) -> Result<PlaybackThrottleStatus, PlaybackThrottleError> {
        let config = self.inner.config().await?;
        let (restore_pending_secs, (wan_sessions, lan_sessions, wan_total_bitrate_bps)) = {
            let runtime = self.inner.runtime_lock();
            let now = Instant::now();
            let pending = [
                runtime.upload_cooldown.remaining(now),
                runtime.download_cooldown.remaining(now),
            ]
            .into_iter()
            .flatten()
            .max();
            (
                pending,
                self.inner.sessions.summary(DEFAULT_WAN_BITRATE_BPS),
            )
        };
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
        self.inner
            .with_lock(async {
                let updated = self.inner.repo.update_config(&patch).await?;
                self.inner.runtime_lock().config = Some(updated.clone());
                self.inner.http.downloader_controls().clear_rejected();
                self.inner.reset_schedule();
                if let Err(error) = self.inner.evaluate_locked(false).await {
                    tracing::debug!("playback throttle immediate evaluate failed: {error}");
                }
                Ok(())
            })
            .await?;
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

    /// 拿到锁再执行；停机时不管在等锁还是执行到哪一步都立即放弃，把锁让给还原。
    async fn with_lock<T>(
        &self,
        operation: impl Future<Output = Result<T, PlaybackThrottleError>>,
    ) -> Result<T, PlaybackThrottleError> {
        self.shutdown
            .run_until_cancelled(async {
                let _guard = self.operation_lock.lock().await;
                operation.await
            })
            .await
            .unwrap_or(Err(PlaybackThrottleError::ShuttingDown))
    }

    /// 只放手，不计算目标；还有播放就锁存，到全部结束再恢复限速。
    async fn restore_locked(&self) -> Result<(), PlaybackThrottleError> {
        self.http.downloader_controls().clear_rejected();
        self.reset_schedule();
        let config = self.config().await?;
        self.runtime_lock().manual_release = config.enabled && !self.sessions.is_empty();
        self.scan(Target::default(), Instant::now(), false).await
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

    /// 只清运行态（保留登录会话与熔断），用于数据库操作失败后立即重新对账。
    fn clear_runtime(&self, downloader_id: i64) {
        self.runtime_lock().downloaders.remove(&downloader_id);
    }

    /// 管理员操作后立即重试：清掉冷却、退避与运行态。
    fn reset_schedule(&self) {
        let mut runtime = self.runtime_lock();
        runtime.upload_cooldown.clear();
        runtime.download_cooldown.clear();
        runtime.downloaders.clear();
    }

    async fn tick(&self) -> Result<(), PlaybackThrottleError> {
        self.with_lock(self.evaluate_locked(true)).await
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

    async fn release_downloader_best_effort(&self, downloader_id: i64, action: &str) -> bool {
        let mut baselines = None;
        let result: Result<(), ReconcileError> = async {
            let record = self.downloaders.get_by_id(downloader_id).await?;
            if let Some(record) = &record {
                self.http
                    .downloader_controls()
                    .state(record)
                    .clear_credentials_rejected();
            }
            let state = self.repo.get_state(downloader_id).await?;
            let (Some(record), Some(state)) = (record, state) else {
                return Ok(());
            };
            baselines = Some(state.ledgers.clone().map(|ledger| ledger.baseline));
            let released = self
                .reconcile_downloader(&record, Some(&state), Target::default(), false)
                .await;
            if released.is_err() {
                self.hand_over_ledger(&record, state).await?;
            }
            released
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(
                downloader_id,
                ?baselines,
                "playback throttle release before downloader {action} failed: {error}"
            );
        }
        result.is_ok()
    }

    /// 没能放手的记录要删掉或改走：同一台还有别的记录时，账本抄一份给它接着还原；
    /// 那里已经有账本就以它为准。
    async fn hand_over_ledger(
        &self,
        old: &DownloaderRecord,
        mut state: PlaybackThrottleState,
    ) -> Result<(), StorageError> {
        let mut heir = None;
        for record in self.downloaders.list_all().await? {
            if record.id != old.id && endpoint_key(&record) == endpoint_key(old) {
                if self.repo.has_state(record.id).await? {
                    return Ok(());
                }
                heir.get_or_insert(record.id);
            }
        }
        if let Some(heir) = heir {
            state.downloader_id = heir;
            self.repo.save_state(&state).await?;
        }
        Ok(())
    }

    /// 账本和已存的不同才写库；四个方向都放手后删掉这一行。
    async fn persist_state(
        &self,
        stored: Option<&PlaybackThrottleState>,
        next: &PlaybackThrottleState,
    ) -> Result<(), StorageError> {
        if stored == Some(next) {
            return Ok(());
        }
        if next.is_occupied() {
            self.repo.save_state(next).await?;
            self.runtime_lock().has_states = true;
        } else {
            self.repo.delete_state(next.downloader_id).await?;
        }
        Ok(())
    }

    async fn refresh_has_states(&self) -> Result<(), PlaybackThrottleError> {
        let has_states = !self.repo.list_states().await?.is_empty();
        self.runtime_lock().has_states = has_states;
        Ok(())
    }

    /// 唯一扫描入口：遍历全部下载器；启用且被配置选中的平分目标总额，否则放手。
    async fn scan(
        &self,
        total: Target,
        now: Instant,
        confirm: bool,
    ) -> Result<(), PlaybackThrottleError> {
        let config = self.config().await?;
        let mut records = self.downloaders.list_all().await?;
        let states = self.repo.list_states().await?;
        self.runtime_lock().has_states = !states.is_empty();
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
        // 这一轮不检查的不留旧诊断。
        self.runtime_lock()
            .downloaders
            .retain(|id, _| jobs.iter().any(|(record, ..)| record.id == *id));
        let share = total.split(jobs.iter().filter(|(_, _, limited)| *limited).count());
        let futures = jobs.into_iter().filter_map(|(record, state, limited)| {
            let target = if limited { share } else { Target::default() };
            self.should_reconcile(record.id, target, now)
                .then_some(async move {
                    let result = self
                        .reconcile_downloader(&record, state.as_ref(), target, confirm)
                        .await;
                    self.runtime_lock()
                        .downloaders
                        .entry(record.id)
                        .or_default()
                        .record_result(record.id, self.check_interval, &result, Instant::now());
                })
        });
        join_all(futures).await;
        Ok(())
    }

    async fn evaluate_locked(&self, confirm: bool) -> Result<(), PlaybackThrottleError> {
        let now = Instant::now();
        let config = self.config().await?;
        let summary = config
            .enabled
            .then(|| self.sessions.summary(DEFAULT_WAN_BITRATE_BPS));
        let (has_states, manual_release) = {
            let mut runtime = self.runtime_lock();
            if summary.is_none_or(|(wan, lan, _)| wan + lan == 0) {
                runtime.manual_release = false;
            }
            (runtime.has_states, runtime.manual_release)
        };
        let target = if !config.enabled || manual_release {
            Target::default()
        } else {
            let (wan_sessions, lan_sessions, wan_total) = summary.unwrap_or((0, 0, 0));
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
            self.runtime_lock().downloaders.clear();
            return Ok(());
        }
        self.scan(target, now, confirm).await
    }

    async fn reconcile_downloader(
        &self,
        record: &DownloaderRecord,
        state: Option<&PlaybackThrottleState>,
        target: Target,
        confirm: bool,
    ) -> Result<(), ReconcileError> {
        let driver = DownloaderDriver::from_record_without_breaker(self.http.clone(), record)?;
        let snapshot = driver.transfer_snapshot().await?;
        self.runtime_lock()
            .downloaders
            .entry(record.id)
            .or_default()
            .alt_speed_enabled = snapshot.alt_speed_enabled;
        let up_desired = target.upload.map(|value| driver.quantize_limit(value));
        let dl_desired = target.download.map(|value| driver.quantize_limit(value));
        let current = [
            snapshot.upload.regular,
            snapshot.download.regular,
            snapshot.upload.alt,
            snapshot.download.alt,
        ];
        let desired = [up_desired, dl_desired, up_desired, dl_desired];
        let mut next = state
            .cloned()
            .unwrap_or_else(|| PlaybackThrottleState::new(record.id));
        let (_, endpoint) = endpoint_key(record);
        if next.endpoint != endpoint {
            // 换了地址：读到的是我们写过的限速，就是同一台，接着用旧账本；否则是另一台，
            // 重新记原值。另一台自己的限速恰好等于写过的数值时分不出来，当成同一台。
            for (ledger, current) in next.ledgers.iter_mut().zip(current) {
                if !current.enabled || !ledger.written.contains(&current.bytes) {
                    *ledger = ThrottleLedger::default();
                }
            }
            next.endpoint = endpoint;
        }
        let mut writes = [None; 4];
        for (index, (current, desired)) in current.into_iter().zip(desired).enumerate() {
            let plan = plan_direction(next.ledgers[index].clone(), current, desired, confirm);
            next.ledgers[index] = plan.ledger;
            writes[index] = plan.write;
        }
        let active = usize::from(snapshot.alt_speed_enabled) * 2;
        let wrote_upload = writes[active].is_some();
        let wrote_download = writes[active + 1].is_some();
        // 先记账再写：没写成、响应丢失或断电，下一次检查都认得出来。
        self.persist_state(state, &next).await?;
        driver.set_global_transfer_limits(writes).await?;
        let mut runtime = self.runtime_lock();
        let downloader = runtime.downloaders.entry(record.id).or_default();
        let settle = self.check_interval * SETTLE_CHECKS;
        let [upload, download] = active_ledgers(&next, snapshot.alt_speed_enabled);
        update_direction_runtime(
            &mut downloader.upload,
            &snapshot.upload,
            &snapshot,
            up_desired,
            wrote_upload,
            upload.written.last().copied(),
            settle,
        );
        update_direction_runtime(
            &mut downloader.download,
            &snapshot.download,
            &snapshot,
            dl_desired,
            wrote_download,
            download.written.last().copied(),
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
                let download = snapshot.download.active(snapshot.alt_speed_enabled);
                let upload = snapshot.upload.active(snapshot.alt_speed_enabled);
                entry.download_limit_bytes = download.bytes;
                entry.download_limit_enabled = download.enabled;
                entry.upload_limit_bytes = upload.bytes;
                entry.upload_limit_enabled = upload.enabled;
                entry.utp_rate_limited = snapshot.utp_rate_limited;
                entry.tcp_overhead_limited = snapshot.tcp_overhead_limited;
            }
            Err(error) => {
                entry.error = Some(if matches!(error, ClientError::AuthRejected(_)) {
                    DIAG_LOGIN_REJECTED
                } else {
                    "preflight_failed"
                });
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
            let alt = downloader_runtime.is_some_and(|runtime| runtime.alt_speed_enabled);
            let ledgers = state.map(|state| active_ledgers(state, alt));
            result.push(PlaybackThrottleDownloaderStatus {
                downloader_id: record.id,
                name: record.name.clone(),
                kind: record.kind.as_str(),
                active: state.is_some(),
                upload: direction_status(
                    ledgers.map(|[upload, _]| upload),
                    downloader_runtime.map(|runtime| &runtime.upload),
                ),
                download: direction_status(
                    ledgers.map(|[_, download]| download),
                    downloader_runtime.map(|runtime| &runtime.download),
                ),
            });
        }
        Ok(result)
    }
}

/// 正在生效的那一套（常规或备用）的上传、下载账本。
fn active_ledgers(state: &PlaybackThrottleState, alt: bool) -> [&ThrottleLedger; 2] {
    let [upload, download, alt_upload, alt_download] = &state.ledgers;
    if alt {
        [alt_upload, alt_download]
    } else {
        [upload, download]
    }
}

fn direction_status(
    ledger: Option<&ThrottleLedger>,
    runtime: Option<&DirectionRuntime>,
) -> PlaybackThrottleDirectionStatus {
    let applied = runtime
        .and_then(|runtime| runtime.applied_limit)
        .unwrap_or_else(|| ledger.and_then(|ledger| ledger.written.last().copied()));
    PlaybackThrottleDirectionStatus {
        baseline_limit_bytes: ledger
            .and_then(|ledger| ledger.baseline)
            .map(|limit| i64::try_from(limit.bytes).unwrap_or(i64::MAX)),
        baseline_limit_enabled: ledger
            .and_then(|ledger| ledger.baseline)
            .map(|limit| limit.enabled),
        applied_limit_bytes: applied.map(|value| i64::try_from(value).unwrap_or(i64::MAX)),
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
    let observed_bps = i64::try_from(direction.speed_bps).unwrap_or(i64::MAX);
    if desired.is_none() || wrote {
        *runtime = DirectionRuntime {
            observed_bps: desired.map(|_| observed_bps),
            settles_at: wrote.then(|| now + settle),
            applied_limit: Some(desired.and(applied)),
            ..DirectionRuntime::default()
        };
        return;
    }
    runtime.applied_limit = Some(applied);
    let Some(limit) = direction.active(snapshot.alt_speed_enabled).limit_cap() else {
        runtime.observed_bps = None;
        runtime.verification_ok = None;
        runtime.diagnostic = Some(DIAG_LIMIT_DISABLED.to_owned());
        return;
    };
    runtime.observed_bps = Some(observed_bps);
    runtime.verification_ok = None;
    runtime.diagnostic = None;
    if runtime.settles_at.is_some_and(|at| now < at) {
        return;
    }
    let threshold =
        ((limit as f64) * VERIFICATION_TOLERANCE_FACTOR) as u64 + VERIFICATION_TOLERANCE_BYTES;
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

fn wan_reserved_kib(total_bps: u64, safety_factor: f64) -> i64 {
    (total_bps as f64 / 8192.0 * safety_factor).ceil() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(bytes: u64, enabled: bool) -> SpeedLimit {
        SpeedLimit { bytes, enabled }
    }

    fn ledger(baseline: Option<SpeedLimit>, written: &[u64]) -> ThrottleLedger {
        ThrottleLedger {
            baseline,
            written: written.to_vec(),
        }
    }

    #[test]
    fn plan_direction_table() {
        const T: u64 = 8_739_840;
        const T2: u64 = T + 1024;
        type PlanCase = (
            &'static str,
            ThrottleLedger,
            SpeedLimit,
            Option<u64>,
            Option<SpeedLimit>,
            Vec<u64>,
            Option<SpeedLimit>,
        );
        let cases: Vec<PlanCase> = vec![
            (
                "fresh lease captures current baseline",
                ledger(None, &[]),
                limit(0, false),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                Some(limit(T, true)),
            ),
            (
                "lower original is never raised",
                ledger(None, &[]),
                limit(200_000, true),
                Some(T),
                Some(limit(200_000, true)),
                vec![200_000],
                None,
            ),
            (
                "disabled nonzero preset is preserved",
                ledger(None, &[]),
                limit(500_000, false),
                Some(300_000),
                Some(limit(500_000, false)),
                vec![300_000],
                Some(limit(300_000, true)),
            ),
            (
                "already at target writes nothing",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, true),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "external higher value becomes new baseline",
                ledger(Some(limit(0, false)), &[T]),
                limit(20_000_000, true),
                Some(T),
                Some(limit(20_000_000, true)),
                vec![T],
                Some(limit(T, true)),
            ),
            (
                "external lower value caps target without write",
                ledger(Some(limit(0, false)), &[T]),
                limit(100_000, true),
                Some(T),
                Some(limit(100_000, true)),
                vec![100_000],
                None,
            ),
            (
                "external value clears old written history",
                ledger(Some(limit(0, false)), &[T, T2]),
                limit(20_000_000, true),
                Some(T2),
                Some(limit(20_000_000, true)),
                vec![T2],
                Some(limit(T2, true)),
            ),
            (
                "release restores baseline",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, true),
                None,
                Some(limit(0, false)),
                vec![T],
                Some(limit(0, false)),
            ),
            (
                "release restores disabled preset raw value",
                ledger(Some(limit(500_000, false)), &[300_000]),
                limit(300_000, true),
                None,
                Some(limit(500_000, false)),
                vec![300_000],
                Some(limit(500_000, false)),
            ),
            (
                "release leaves external value untouched",
                ledger(Some(limit(0, false)), &[T]),
                limit(20_000_000, true),
                None,
                None,
                vec![],
                None,
            ),
            (
                "release without ownership is a no-op",
                ledger(None, &[]),
                limit(0, false),
                None,
                None,
                vec![],
                None,
            ),
            (
                "crash after write before response still restores",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, true),
                None,
                Some(limit(0, false)),
                vec![T],
                Some(limit(0, false)),
            ),
            (
                "pending write equal to disabled original is retried",
                ledger(Some(limit(T, false)), &[T]),
                limit(T, false),
                Some(T),
                Some(limit(T, false)),
                vec![T],
                Some(limit(T, true)),
            ),
            (
                "pending write differing from disabled original is retried",
                ledger(Some(limit(100_000, false)), &[T]),
                limit(100_000, false),
                Some(T),
                Some(limit(100_000, false)),
                vec![T],
                Some(limit(T, true)),
            ),
            (
                "response lost with switch on confirms without write",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, true),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "response lost then user switches off holds",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, false),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "qbittorrent set to unlimited lets go",
                ledger(Some(limit(100_000_000, true)), &[T]),
                limit(0, false),
                Some(T),
                Some(limit(100_000_000, true)),
                vec![T],
                None,
            ),
            (
                "transmission uncheck and set zero lets go",
                ledger(Some(limit(100_000, false)), &[T]),
                limit(0, false),
                Some(T),
                Some(limit(100_000, false)),
                vec![T],
                None,
            ),
            (
                "transmission enabled zero baseline uncheck lets go",
                ledger(Some(limit(0, true)), &[0]),
                limit(0, false),
                Some(T),
                Some(limit(0, true)),
                vec![0],
                None,
            ),
            (
                "transmission alt zero is stop and becomes baseline",
                ledger(Some(limit(100_000, true)), &[100_000]),
                limit(0, true),
                Some(T),
                Some(limit(0, true)),
                vec![0],
                None,
            ),
            (
                "client restart original values is limited again",
                ledger(Some(limit(100_000, false)), &[T]),
                limit(100_000, false),
                Some(T),
                Some(limit(100_000, false)),
                vec![T],
                Some(limit(T, true)),
            ),
            (
                "target change keeps ownership and appends target",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, true),
                Some(T2),
                Some(limit(0, false)),
                vec![T, T2],
                Some(limit(T2, true)),
            ),
            (
                "target change not written then user off holds",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, false),
                Some(T2),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "release after held target change restores baseline",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, false),
                None,
                Some(limit(0, false)),
                vec![T],
                Some(limit(0, false)),
            ),
            (
                "user switches off holds",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, false),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "user switches off and changes value holds",
                ledger(Some(limit(0, false)), &[T]),
                limit(2_000_000, false),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "user re-enables resumes original baseline",
                ledger(Some(limit(0, false)), &[T]),
                limit(T, true),
                Some(T),
                Some(limit(0, false)),
                vec![T],
                None,
            ),
            (
                "user re-enables with changed value adopts new baseline",
                ledger(Some(limit(0, false)), &[T]),
                limit(20_000_000, true),
                Some(T),
                Some(limit(20_000_000, true)),
                vec![T],
                Some(limit(T, true)),
            ),
            (
                "release while switch off restores baseline bytes only",
                ledger(Some(limit(100_000, true)), &[T]),
                limit(T, false),
                None,
                Some(limit(100_000, true)),
                vec![T],
                Some(limit(100_000, false)),
            ),
            (
                "release leaves changed value while switch off untouched",
                ledger(Some(limit(0, false)), &[T]),
                limit(2_000_000, false),
                None,
                None,
                vec![],
                None,
            ),
            (
                "playback resumes before the restore is confirmed",
                ledger(Some(limit(0, false)), &[T]),
                limit(0, false),
                Some(T2),
                Some(limit(0, false)),
                vec![T, T2],
                Some(limit(T2, true)),
            ),
            (
                "release while switch off restores disabled baseline",
                ledger(Some(limit(500_000, false)), &[T]),
                limit(T, false),
                None,
                Some(limit(500_000, false)),
                vec![T],
                Some(limit(500_000, false)),
            ),
            (
                "user switches on at written baseline is treated as stale",
                ledger(Some(limit(100_000, false)), &[100_000]),
                limit(100_000, true),
                None,
                Some(limit(100_000, false)),
                vec![100_000],
                Some(limit(100_000, false)),
            ),
            (
                "release after pending write with switch off writes nothing",
                ledger(Some(limit(T, false)), &[T]),
                limit(T, false),
                None,
                None,
                vec![],
                None,
            ),
            (
                "stale readback matching older written value rewrites target",
                ledger(Some(limit(0, false)), &[T, T2]),
                limit(T, true),
                Some(T2),
                Some(limit(0, false)),
                vec![T, T2],
                Some(limit(T2, true)),
            ),
            (
                "release with stale readback matching older value restores",
                ledger(Some(limit(0, false)), &[T, T2]),
                limit(T, true),
                None,
                Some(limit(0, false)),
                vec![T, T2],
                Some(limit(0, false)),
            ),
        ];
        for (name, ledger, current, desired, baseline, written, write) in cases {
            let plan = plan_direction(ledger, current, desired, true);
            assert_eq!(plan.ledger.baseline, baseline, "{name}: baseline");
            assert_eq!(plan.ledger.written, written, "{name}: written");
            assert_eq!(plan.write, write, "{name}: write");
        }
    }

    #[test]
    fn normalize_base_url_strips_rpc_path_only_for_transmission() {
        assert_eq!(
            normalize_downloader_endpoint(
                DownloaderKind::Transmission,
                "http://host:9091/transmission/rpc/"
            ),
            "http://host:9091"
        );
        assert_eq!(
            normalize_downloader_endpoint(
                DownloaderKind::Qbittorrent,
                "http://host:8080/transmission/rpc/"
            ),
            "http://host:8080/transmission/rpc"
        );
    }

    #[test]
    fn remember_written_moves_target_to_end_and_caps_history() {
        let mut written: Vec<u64> = (1..=MAX_THROTTLE_WRITTEN as u64).collect();
        remember_written(&mut written, 5);
        assert_eq!(written.last(), Some(&5));
        assert_eq!(written.len(), MAX_THROTTLE_WRITTEN);
        assert!(written.contains(&1));
        remember_written(&mut written, 65);
        assert_eq!(written.last(), Some(&65));
        assert_eq!(written.len(), MAX_THROTTLE_WRITTEN);
        assert!(!written.contains(&1));
        let before = written.clone();
        remember_written(&mut written, 65);
        assert_eq!(written, before);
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
        assert_eq!(wan_reserved_kib(1, 1.0), 1);
        assert_eq!(wan_reserved_kib(0, 1.5), 0);
    }

    #[test]
    fn session_summary_uses_effective_wan_bitrate() {
        let tracker = PlaybackSessionTracker::new();
        tracker.report("a", "8.8.8.8".parse().expect("ip"), None);
        tracker.report("b", "10.0.0.1".parse().expect("ip"), None);
        tracker.report("c", "8.8.4.4".parse().expect("ip"), Some(5_000_000));
        assert_eq!(tracker.summary(DEFAULT_WAN_BITRATE_BPS), (2, 1, 17_000_000));
    }

    #[test]
    fn check_backoff_grows_and_resets_after_success() {
        let interval = Duration::from_secs(5);
        let now = Instant::now();
        let failed = || Err(ClientError::Timeout("test".to_owned()).into());
        let mut runtime = DownloaderRuntime::default();
        let mut next_check = |result: Result<(), ReconcileError>| {
            runtime.record_result(1, interval, &result, now);
            runtime
                .next_check_at
                .expect("next check")
                .duration_since(now)
                .as_secs()
        };
        for seconds in [5, 10, 20, 40, 60, 60] {
            assert_eq!(next_check(failed()), seconds);
        }
        assert_eq!(next_check(Ok(())), 5);
        assert_eq!(next_check(failed()), 5, "success must reset the backoff");
    }
}
