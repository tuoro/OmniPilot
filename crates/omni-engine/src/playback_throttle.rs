//! 可选（默认关闭）四闭环播放智能限速引擎。
//!
//! 闭环 1：下载器能力预检（只读，绝不静默修改用户偏好）；
//! 闭环 2：首次施加限速前原子持久化原始常规限速，启动时崩溃恢复；
//! 闭环 3：LAN / WAN 分流策略（WAN 动态预留上行、仅 LAN 播放可暂停下载、
//!        冷却后恢复；绝不暂停做种、绝不使用下载器自带备用限速开关）；
//! 闭环 4：下发 5 秒后实效校验并给出根因诊断。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use omni_clients::{DirectionLimitUpdate, DownloaderDriver, HttpClient};
use omni_core::{PlaybackSessionSnapshot, PlaybackSessionTracker, is_lan_ip as core_is_lan_ip};
use omni_storage::{
    DownloadStatus, DownloaderKind, DownloaderRecord, DownloaderRepo, PlaybackThrottleConfig,
    PlaybackThrottleConfigPatch, PlaybackThrottleRepo, PlaybackThrottleState, StorageError,
    ThrottleOriginalLimits, unix_now,
};
use serde::Serialize;
use thiserror::Error;
use tokio::task::JoinHandle;

/// 单路未知码率 WAN 会话的兜底码率（12 Mbps）。
pub const DEFAULT_WAN_BITRATE_BPS: u64 = 12_000_000;
/// 5 秒实效校验容差（64 KiB/s）。
pub const VERIFICATION_TOLERANCE_BYTES: u64 = 65_536;
/// 实效校验倍率容差（1.25x）。
pub const VERIFICATION_TOLERANCE_FACTOR: f64 = 1.25;
/// 默认后台 tick 间隔。
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(1);
/// 默认下发限速后的实效校验延迟（5 秒）。
pub const DEFAULT_VERIFICATION_DELAY: Duration = Duration::from_secs(5);
/// 实效校验的最小间隔（秒）：同一激活状态 5 秒内绝不重复查询下载器。
pub const MIN_VERIFICATION_INTERVAL_SECS: i64 = 5;
/// 关闭态残留 `active` 状态恢复失败后的重试退避（30 秒）。
pub const DISABLED_RESTORE_RETRY: Duration = Duration::from_secs(30);
/// 诊断码：疑似 uTP/TCP 开销绕过。
pub const DIAG_UTP_OR_OVERHEAD_BYPASS: &str = "utp_or_overhead_bypass_suspected";
/// 诊断码：下载器当前限速被外部覆盖。
pub const DIAG_EXTERNAL_LIMIT_OVERRIDDEN: &str = "external_limit_overridden";
/// 诊断码：实际上传持续超过阈值。
pub const DIAG_THROUGHPUT_EXCEEDS_LIMIT: &str = "throughput_exceeds_limit";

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

/// 判断 IP 是否属于 LAN（转发 [`omni_core::is_lan_ip`]）。
#[must_use]
pub fn is_lan_ip(ip: std::net::IpAddr) -> bool {
    core_is_lan_ip(ip)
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
    /// 是否处于激活限速状态。
    pub active: bool,
    /// 原始下载限速（字节/秒）。
    pub original_download_limit_bytes: Option<i64>,
    /// 原始下载限速是否启用。
    pub original_download_limit_enabled: Option<bool>,
    /// 原始上传限速（字节/秒）。
    pub original_upload_limit_bytes: Option<i64>,
    /// 原始上传限速是否启用。
    pub original_upload_limit_enabled: Option<bool>,
    /// 本次下发的上传限速（字节/秒）。
    pub applied_upload_limit_bytes: Option<i64>,
    /// 本次由服务端暂停的种子数量。
    pub paused_torrents_count: usize,
    /// 最近一次预检发现的绕过风险码。
    pub bypass_risks: Vec<String>,
    /// 最近一次实效校验时间（Unix 秒）。
    pub last_verified_at: Option<i64>,
    /// 最近一次观测到的上传速率（字节/秒）。
    pub last_observed_up_bps: Option<i64>,
    /// 最近一次实效校验是否通过。
    pub last_verification_ok: Option<bool>,
    /// 最近一次实效校验诊断码。
    pub last_diagnostic: Option<String>,
}

/// 播放智能限速总览状态。
#[derive(Debug, Clone, Serialize)]
pub struct PlaybackThrottleStatus {
    /// 当前配置。
    pub config: PlaybackThrottleConfig,
    /// 活跃 WAN 会话数。
    pub wan_sessions: usize,
    /// 活跃 LAN 会话数。
    pub lan_sessions: usize,
    /// 活跃 WAN 会话有效总码率（未知码率按 12 Mbps 兜底）。
    pub wan_total_bitrate_bps: u64,
    /// 冷却恢复剩余秒数（无待恢复时为 `None`）。
    pub restore_pending_secs: Option<u64>,
    /// 汇总去重后的绕过风险码。
    pub bypass_risks: Vec<String>,
    /// 每下载器当前限速/恢复/实效校验状态。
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
    /// Transmission `alt-speed-enabled`（qBittorrent 为 `None`）。
    pub alt_speed_enabled: Option<bool>,
}

/// 播放智能限速服务（可克隆共享，内部串行化所有外部副作用）。
#[derive(Clone)]
pub struct PlaybackThrottleService {
    inner: Arc<Inner>,
}

struct Inner {
    repo: PlaybackThrottleRepo,
    downloaders: DownloaderRepo,
    http: HttpClient,
    sessions: PlaybackSessionTracker,
    operation_lock: tokio::sync::Mutex<()>,
    applied_at: Mutex<HashMap<i64, Instant>>,
    preflight_risks: Mutex<HashMap<i64, Vec<String>>>,
    restore_deadline: Mutex<Option<Instant>>,
    disabled_retry_at: Mutex<Option<Instant>>,
    verification_delay: Duration,
    tick_interval: Duration,
    ticker: Mutex<Option<JoinHandle<()>>>,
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
            let mut guard = self.ticker.lock().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

impl PlaybackThrottleService {
    /// 构造服务（默认关闭配置由数据库决定；不自动启动后台 ticker）。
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
                applied_at: Mutex::new(HashMap::new()),
                preflight_risks: Mutex::new(HashMap::new()),
                restore_deadline: Mutex::new(None),
                disabled_retry_at: Mutex::new(None),
                verification_delay: DEFAULT_VERIFICATION_DELAY,
                tick_interval: DEFAULT_TICK_INTERVAL,
                ticker: Mutex::new(None),
            }),
        }
    }

    /// 共享的活跃播放会话注册表。
    #[must_use]
    pub fn sessions(&self) -> PlaybackSessionTracker {
        self.inner.sessions.clone()
    }

    /// 覆盖实效校验延迟（仅测试/调优使用，需在克隆前调用）。
    #[must_use]
    pub fn with_verification_delay(mut self, delay: Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.verification_delay = delay;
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
        let mut guard = self
            .inner
            .ticker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return;
        }
        let service = self.clone();
        let interval = self.inner.tick_interval;
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if let Err(error) = service.tick().await {
                    tracing::debug!("playback throttle tick failed: {error}");
                }
            }
        });
        *guard = Some(handle);
    }

    /// 执行一次完整评估（由后台 ticker、配置变更或测试直接触发）。
    pub async fn tick(&self) -> Result<(), PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        self.inner.evaluate_locked().await
    }

    /// 启动时崩溃恢复：立即还原全部 `active = 1` 残留记录的原始限速与暂停列表。
    pub async fn recover_stale_throttles(&self) -> Result<Vec<i64>, PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let restored = self.inner.restore_active_states_locked().await?;
        self.inner.clear_restore_deadline();
        Ok(restored)
    }

    /// 管理员手动一键解除全部限速并恢复原始限速与被暂停任务。
    pub async fn restore_all(&self) -> Result<Vec<i64>, PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let restored = self.inner.restore_active_states_locked().await?;
        self.inner.clear_restore_deadline();
        Ok(restored)
    }

    /// 读取总览状态（不触发下载器网络调用）。
    pub async fn status(&self) -> Result<PlaybackThrottleStatus, PlaybackThrottleError> {
        let config = self.inner.repo.get_config().await?;
        let snapshots = self.inner.sessions.snapshot();
        let (wan_sessions, lan_sessions, wan_total_bitrate_bps) = summarize_sessions(&snapshots);
        let downloaders = self.inner.status_downloaders(&config).await?;
        let mut bypass_risks: Vec<String> = Vec::new();
        for entry in &downloaders {
            for risk in &entry.bypass_risks {
                if !bypass_risks.contains(risk) {
                    bypass_risks.push(risk.clone());
                }
            }
        }
        let restore_pending_secs = {
            let guard = self
                .inner
                .restore_deadline
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.map(|deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs()
                    .max(1)
            })
        };
        Ok(PlaybackThrottleStatus {
            config,
            wan_sessions,
            lan_sessions,
            wan_total_bitrate_bps,
            restore_pending_secs,
            bypass_risks,
            downloaders,
        })
    }

    /// 原子更新配置；从 `enabled=true` 切到 `false` 时立即完整恢复。
    pub async fn update_config(
        &self,
        patch: PlaybackThrottleConfigPatch,
    ) -> Result<PlaybackThrottleStatus, PlaybackThrottleError> {
        let _guard = self.inner.operation_lock.lock().await;
        let previous = self.inner.repo.get_config().await?;
        let updated = self.inner.repo.update_config(&patch).await?;
        if previous.enabled && !updated.enabled {
            let _ = self.inner.restore_active_states_locked().await?;
            self.inner.clear_restore_deadline();
            self.inner
                .schedule_disabled_retry_if_active(Instant::now())
                .await;
        } else if updated.enabled {
            if let Err(error) = self.inner.evaluate_locked().await {
                tracing::debug!("playback throttle immediate evaluate failed: {error}");
            }
        } else {
            // 关闭状态下也清理可能残留的激活记录（防御性）。
            let _ = self.inner.restore_active_states_locked().await?;
            self.inner.clear_restore_deadline();
            self.inner
                .schedule_disabled_retry_if_active(Instant::now())
                .await;
        }
        drop(_guard);
        self.status().await
    }

    /// 对目标下载器实时执行只读能力预检。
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
    fn clear_restore_deadline(&self) {
        let mut guard = self
            .restore_deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    fn disabled_retry_at(&self) -> Option<Instant> {
        let guard = self
            .disabled_retry_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    fn set_disabled_retry_at(&self, at: Option<Instant>) {
        let mut guard = self
            .disabled_retry_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = at;
    }

    /// 关闭态恢复后若仍有残留 `active` 状态，安排 30 秒退避再重试。
    async fn schedule_disabled_retry_if_active(&self, now: Instant) {
        let remaining = match self.repo.list_states().await {
            Ok(states) => states.into_iter().any(|state| state.active),
            Err(_) => true,
        };
        self.set_disabled_retry_at(if remaining {
            Some(now + DISABLED_RESTORE_RETRY)
        } else {
            None
        });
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
                if id <= 0 {
                    return Err(PlaybackThrottleError::InvalidInput {
                        field: "downloader_ids",
                        message: "downloader_ids must be positive integers".to_owned(),
                    });
                }
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                let Some(record) = self.downloaders.get_by_id(id).await? else {
                    return Err(PlaybackThrottleError::NotFound(format!(
                        "downloader {id} not found"
                    )));
                };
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
        match driver.preflight_throttle().await {
            Ok(preflight) => {
                entry.ok = true;
                entry.bypass_risks = preflight.bypass_risks;
                self.set_preflight_risks(record.id, entry.bypass_risks.clone());
                entry.download_limit_bytes = preflight.download_limit_bytes;
                entry.download_limit_enabled = preflight.download_limit_enabled;
                entry.upload_limit_bytes = preflight.upload_limit_bytes;
                entry.upload_limit_enabled = preflight.upload_limit_enabled;
                entry.utp_rate_limited = preflight.utp_rate_limited;
                entry.tcp_overhead_limited = preflight.tcp_overhead_limited;
                entry.alt_speed_enabled = preflight.alt_speed_enabled;
            }
            Err(_) => {
                entry.error = Some("preflight_failed");
                self.set_preflight_risks(record.id, Vec::new());
            }
        }
        entry
    }

    async fn status_downloaders(
        &self,
        config: &PlaybackThrottleConfig,
    ) -> Result<Vec<PlaybackThrottleDownloaderStatus>, PlaybackThrottleError> {
        let records = self.downloaders.list_all().await?;
        let states = self.repo.list_states().await?;
        let state_by_id: HashMap<i64, PlaybackThrottleState> = states
            .into_iter()
            .map(|state| (state.downloader_id, state))
            .collect();
        let record_by_id: HashMap<i64, DownloaderRecord> = records
            .iter()
            .map(|record| (record.id, record.clone()))
            .collect();
        let mut ids: Vec<i64> = Vec::new();
        for record in &records {
            let targeted = record.is_active
                && (config.downloader_ids.is_empty() || config.downloader_ids.contains(&record.id));
            let has_state = state_by_id
                .get(&record.id)
                .is_some_and(|state| state.active);
            if targeted || has_state {
                ids.push(record.id);
            }
        }
        for id in config
            .downloader_ids
            .iter()
            .copied()
            .chain(state_by_id.keys().copied())
        {
            if !ids.contains(&id)
                && (config.downloader_ids.contains(&id)
                    || state_by_id.get(&id).is_some_and(|state| state.active))
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            let record = record_by_id.get(&id);
            let state = state_by_id.get(&id);
            result.push(PlaybackThrottleDownloaderStatus {
                downloader_id: id,
                name: record.map(|record| record.name.clone()).unwrap_or_default(),
                kind: record.map_or("unknown", |record| kind_label(record.kind)),
                active: state.is_some_and(|state| state.active),
                original_download_limit_bytes: state.and_then(|state| state.orig_dl_limit_bytes),
                original_download_limit_enabled: state
                    .and_then(|state| state.orig_dl_limit_enabled),
                original_upload_limit_bytes: state.and_then(|state| state.orig_up_limit_bytes),
                original_upload_limit_enabled: state.and_then(|state| state.orig_up_limit_enabled),
                applied_upload_limit_bytes: state.and_then(|state| state.applied_up_limit_bytes),
                paused_torrents_count: state.map_or(0, |state| state.paused_hashes.len()),
                bypass_risks: self.preflight_risks_for(id),
                last_verified_at: state.and_then(|state| state.last_verified_at),
                last_observed_up_bps: state.and_then(|state| state.last_observed_up_bps),
                last_verification_ok: state.and_then(|state| state.last_verification_ok),
                last_diagnostic: state.and_then(|state| state.last_diagnostic.clone()),
            });
        }
        Ok(result)
    }

    async fn evaluate_locked(&self) -> Result<(), PlaybackThrottleError> {
        let config = self.repo.get_config().await?;
        if !config.enabled {
            self.clear_restore_deadline();
            let has_active = self
                .repo
                .list_states()
                .await?
                .into_iter()
                .any(|state| state.active);
            if !has_active {
                self.set_disabled_retry_at(None);
                return Ok(());
            }
            let now = Instant::now();
            if self
                .disabled_retry_at()
                .is_some_and(|retry_at| now < retry_at)
            {
                return Ok(());
            }
            match self.restore_active_states_locked().await {
                Ok(_) => {
                    self.schedule_disabled_retry_if_active(now).await;
                }
                Err(error) => {
                    self.set_disabled_retry_at(Some(now + DISABLED_RESTORE_RETRY));
                    return Err(error);
                }
            }
            return Ok(());
        }
        let targets = self.target_downloaders(&config).await?;
        let target_ids: Vec<i64> = targets.iter().map(|record| record.id).collect();

        // 配置收窄或下载器停用后，不再属于目标的激活记录立即恢复。
        let states = self.repo.list_states().await?;
        for state in states.iter().filter(|state| state.active) {
            if !target_ids.contains(&state.downloader_id) {
                let record = self.downloaders.get_by_id(state.downloader_id).await?;
                if self.restore_state_locked(state, record.as_ref()).await? {
                    self.applied_at_remove(state.downloader_id);
                }
            }
        }

        let snapshots = self.sessions.snapshot();
        let wan: Vec<&PlaybackSessionSnapshot> =
            snapshots.iter().filter(|session| !session.is_lan).collect();
        let lan: Vec<&PlaybackSessionSnapshot> =
            snapshots.iter().filter(|session| session.is_lan).collect();
        let now_unix = unix_now();
        let now = Instant::now();

        if !wan.is_empty() {
            self.clear_restore_deadline();
            let wan_bitrates: Vec<Option<u64>> =
                wan.iter().map(|session| session.bitrate_bps).collect();
            let reserved_kbps = wan_reserved_kbps(&wan_bitrates, config.wan_safety_factor);
            let target_up_kbps = if config.total_upload_kbps > 0 {
                Some(
                    config
                        .total_upload_kbps
                        .saturating_sub(reserved_kbps)
                        .max(config.min_upload_floor_kbps),
                )
            } else {
                None
            };
            for record in &targets {
                if let Err(error) = self
                    .apply_wan_target(record, target_up_kbps, now_unix, now)
                    .await
                {
                    tracing::warn!(
                        downloader_id = record.id,
                        "playback throttle WAN apply skipped: {error}"
                    );
                }
            }
        } else if !lan.is_empty() {
            self.clear_restore_deadline();
            for record in &targets {
                if let Err(error) = self
                    .apply_lan_target(record, config.lan_pause_downloading, now_unix)
                    .await
                {
                    tracing::warn!(
                        downloader_id = record.id,
                        "playback throttle LAN apply skipped: {error}"
                    );
                }
            }
        } else {
            let active_states: Vec<PlaybackThrottleState> = self
                .repo
                .list_states()
                .await?
                .into_iter()
                .filter(|state| state.active)
                .collect();
            if active_states.is_empty() {
                self.clear_restore_deadline();
            } else {
                let deadline = {
                    let mut guard = self
                        .restore_deadline
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    match *guard {
                        Some(deadline) => deadline,
                        None => {
                            let deadline = now
                                + Duration::from_secs(
                                    u64::try_from(config.cooldown_secs).unwrap_or(45),
                                );
                            *guard = Some(deadline);
                            deadline
                        }
                    }
                };
                if now >= deadline {
                    let _ = self.restore_active_states_locked().await?;
                    self.clear_restore_deadline();
                }
            }
        }

        self.verify_active_targets(&targets, now_unix, now).await;
        Ok(())
    }

    async fn ensure_active(
        &self,
        record: &DownloaderRecord,
        now_unix: i64,
    ) -> Result<(PlaybackThrottleState, DownloaderDriver), PlaybackThrottleError> {
        if let Some(state) = self.repo.get_state(record.id).await? {
            if state.active {
                let driver = DownloaderDriver::from_record(self.http.clone(), record)
                    .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
                return Ok((state, driver));
            }
        }
        let driver = DownloaderDriver::from_record(self.http.clone(), record)
            .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        let limits = driver
            .get_global_transfer_limits()
            .await
            .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
        if let Ok(preflight) = driver.preflight_throttle().await {
            self.set_preflight_risks(record.id, preflight.bypass_risks);
        }
        let original = ThrottleOriginalLimits {
            download_limit_bytes: i64::try_from(limits.download_limit_bytes).unwrap_or(i64::MAX),
            download_limit_enabled: limits.download_limit_enabled,
            upload_limit_bytes: i64::try_from(limits.upload_limit_bytes).unwrap_or(i64::MAX),
            upload_limit_enabled: limits.upload_limit_enabled,
        };
        let state = self
            .repo
            .begin_active(record.id, &original, now_unix)
            .await?;
        Ok((state, driver))
    }

    async fn apply_wan_target(
        &self,
        record: &DownloaderRecord,
        target_up_kbps: Option<i64>,
        now_unix: i64,
        now: Instant,
    ) -> Result<(), PlaybackThrottleError> {
        let (state, driver) = self.ensure_active(record, now_unix).await?;
        let orig_up_bytes = effective_original_upload_bytes(&state);
        let orig_up_raw = raw_original_upload_bytes(&state);
        let orig_up_enabled = state.orig_up_limit_enabled.unwrap_or(false);
        let applied_bytes = match target_up_kbps {
            Some(kbps) => {
                let target_bytes = kbps
                    .max(1)
                    .saturating_mul(1024)
                    .try_into()
                    .unwrap_or(u64::MAX);
                if orig_up_bytes > 0 && orig_up_bytes < target_bytes {
                    Some(orig_up_bytes)
                } else {
                    Some(target_bytes)
                }
            }
            None => None,
        };
        let applied_opt = applied_bytes.map(|bytes| i64::try_from(bytes).unwrap_or(i64::MAX));
        // 仅当上传方向确实被我们修改/需要恢复时才读取并写入；绝不触碰下载方向。
        if state.applied_up_limit_bytes != applied_opt {
            let (desired_effective, update) = match applied_bytes {
                Some(bytes) => (
                    bytes,
                    DirectionLimitUpdate {
                        limit_bytes: bytes,
                        enabled: true,
                    },
                ),
                None => (
                    orig_up_bytes,
                    DirectionLimitUpdate {
                        limit_bytes: orig_up_raw,
                        enabled: orig_up_enabled,
                    },
                ),
            };
            let current = driver
                .get_global_transfer_limits()
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            let current_effective = if current.upload_limit_enabled {
                current.upload_limit_bytes
            } else {
                0
            };
            if current_effective != desired_effective {
                driver
                    .set_global_transfer_limits(Some(update), None)
                    .await
                    .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            }
        }
        let mut paused = state.paused_hashes.clone();
        if !paused.is_empty() {
            driver
                .resume_torrents(&paused)
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            paused.clear();
        }
        let changed = state.applied_up_limit_bytes != applied_opt || state.paused_hashes != paused;
        if changed {
            self.repo
                .update_applied(record.id, applied_opt, &paused, now_unix)
                .await?;
            if applied_opt.is_some() {
                self.applied_at_set(record.id, now);
            } else {
                self.applied_at_remove(record.id);
            }
        } else if applied_opt.is_some() && !self.applied_at_contains(record.id) {
            self.applied_at_set(record.id, now);
        }
        Ok(())
    }

    async fn apply_lan_target(
        &self,
        record: &DownloaderRecord,
        lan_pause_downloading: bool,
        now_unix: i64,
    ) -> Result<(), PlaybackThrottleError> {
        let existing = self.repo.get_state(record.id).await?;
        if !existing.as_ref().is_some_and(|state| state.active) && !lan_pause_downloading {
            return Ok(());
        }
        let (state, driver) = self.ensure_active(record, now_unix).await?;
        let orig_up_bytes = effective_original_upload_bytes(&state);
        if state.applied_up_limit_bytes.is_some() {
            let update = DirectionLimitUpdate {
                limit_bytes: raw_original_upload_bytes(&state),
                enabled: state.orig_up_limit_enabled.unwrap_or(false),
            };
            let current = driver
                .get_global_transfer_limits()
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            let current_effective = if current.upload_limit_enabled {
                current.upload_limit_bytes
            } else {
                0
            };
            if current_effective != orig_up_bytes {
                driver
                    .set_global_transfer_limits(Some(update), None)
                    .await
                    .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            }
        }
        let mut paused = state.paused_hashes.clone();
        if lan_pause_downloading {
            let torrents = driver
                .list_torrents()
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            let mut newly_paused = Vec::new();
            for torrent in torrents {
                if torrent.status == DownloadStatus::Downloading
                    && !paused.contains(&torrent.info_hash)
                    && !newly_paused.contains(&torrent.info_hash)
                {
                    newly_paused.push(torrent.info_hash);
                }
            }
            if !newly_paused_is_empty(&newly_paused) {
                // 先暂停成功，再持久化实际暂停成功的 hash，避免瞬时失败后永久跳过重试。
                driver
                    .pause_torrents(&newly_paused)
                    .await
                    .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
                paused.extend(newly_paused.iter().cloned());
                self.repo
                    .update_applied(record.id, None, &paused, now_unix)
                    .await?;
            }
        } else if !paused.is_empty() {
            driver
                .resume_torrents(&paused)
                .await
                .map_err(|error| PlaybackThrottleError::Internal(error.to_string()))?;
            paused.clear();
        }
        if state.applied_up_limit_bytes.is_some() || state.paused_hashes != paused {
            self.repo
                .update_applied(record.id, None, &paused, now_unix)
                .await?;
            self.applied_at_remove(record.id);
        }
        Ok(())
    }

    async fn verify_active_targets(
        &self,
        targets: &[DownloaderRecord],
        now_unix: i64,
        now: Instant,
    ) {
        if targets.is_empty() {
            return;
        }
        let states = match self.repo.list_states().await {
            Ok(states) => states,
            Err(error) => {
                tracing::debug!("playback throttle verification state load failed: {error}");
                return;
            }
        };
        for state in states {
            if !state.active {
                continue;
            }
            let Some(applied) = state.applied_up_limit_bytes.filter(|value| *value > 0) else {
                continue;
            };
            let Some(record) = targets
                .iter()
                .find(|record| record.id == state.downloader_id)
            else {
                continue;
            };
            // 实效校验至少间隔 5 秒，避免每 1 秒 tick 重复打 RPC。
            if state
                .last_verified_at
                .is_some_and(|last| now_unix.saturating_sub(last) < MIN_VERIFICATION_INTERVAL_SECS)
            {
                continue;
            }
            let applied_at = self.applied_at_get(state.downloader_id).unwrap_or(now);
            if now.saturating_duration_since(applied_at) < self.verification_delay {
                continue;
            }
            let driver = match DownloaderDriver::from_record(self.http.clone(), record) {
                Ok(driver) => driver,
                Err(error) => {
                    tracing::debug!(
                        downloader_id = record.id,
                        "playback throttle verification driver invalid: {error}"
                    );
                    continue;
                }
            };
            let status = match driver.get_global_transfer_status().await {
                Ok(status) => status,
                Err(error) => {
                    tracing::debug!(
                        downloader_id = record.id,
                        "playback throttle verification status failed: {error}"
                    );
                    continue;
                }
            };
            let applied_bytes = u64::try_from(applied).unwrap_or(u64::MAX);
            let threshold = ((applied_bytes as f64) * VERIFICATION_TOLERANCE_FACTOR) as u64
                + VERIFICATION_TOLERANCE_BYTES;
            let ok = status.upload_speed_bps <= threshold;
            let diagnostic = if ok {
                None
            } else {
                let risks = match driver.preflight_throttle().await {
                    Ok(preflight) => {
                        self.set_preflight_risks(record.id, preflight.bypass_risks.clone());
                        preflight.bypass_risks
                    }
                    Err(_) => self.preflight_risks_for(record.id),
                };
                if risks.iter().any(|risk| {
                    risk == "qb_utp_rate_not_limited" || risk == "qb_tcp_overhead_not_limited"
                }) {
                    Some(DIAG_UTP_OR_OVERHEAD_BYPASS)
                } else if status.upload_limit_bytes != applied_bytes {
                    Some(DIAG_EXTERNAL_LIMIT_OVERRIDDEN)
                } else {
                    Some(DIAG_THROUGHPUT_EXCEEDS_LIMIT)
                }
            };
            let observed = i64::try_from(status.upload_speed_bps).unwrap_or(i64::MAX);
            if let Err(error) = self
                .repo
                .update_verification(state.downloader_id, observed, ok, diagnostic, now_unix)
                .await
            {
                tracing::debug!(
                    downloader_id = state.downloader_id,
                    "playback throttle verification persist failed: {error}"
                );
            }
        }
    }

    async fn restore_active_states_locked(&self) -> Result<Vec<i64>, PlaybackThrottleError> {
        let states = self.repo.list_states().await?;
        let mut restored = Vec::new();
        for state in states.into_iter().filter(|state| state.active) {
            let record = self.downloaders.get_by_id(state.downloader_id).await?;
            if self.restore_state_locked(&state, record.as_ref()).await? {
                self.applied_at_remove(state.downloader_id);
                restored.push(state.downloader_id);
            }
        }
        Ok(restored)
    }

    /// 恢复单个下载器；仅当限速恢复与暂停列表恢复都成功（或下载器已不存在）时
    /// 清除激活态，否则保留 `active = 1` 以便后续 tick 重试。
    async fn restore_state_locked(
        &self,
        state: &PlaybackThrottleState,
        record: Option<&DownloaderRecord>,
    ) -> Result<bool, PlaybackThrottleError> {
        let now_unix = unix_now();
        let Some(record) = record else {
            self.repo
                .clear_active(state.downloader_id, now_unix)
                .await?;
            return Ok(true);
        };
        let driver = match DownloaderDriver::from_record(self.http.clone(), record) {
            Ok(driver) => driver,
            Err(error) => {
                tracing::warn!(
                    downloader_id = record.id,
                    "playback throttle restore driver invalid: {error}"
                );
                return Ok(false);
            }
        };
        // 仅恢复实际被我们修改过的上传方向；绝不写入下载方向（可能已被管理员中途修改）。
        let limits_ok = if state.applied_up_limit_bytes.is_some() {
            let update = DirectionLimitUpdate {
                limit_bytes: raw_original_upload_bytes(state),
                enabled: state.orig_up_limit_enabled.unwrap_or(false),
            };
            match driver.set_global_transfer_limits(Some(update), None).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(
                        downloader_id = record.id,
                        "playback throttle restore limits failed: {error}"
                    );
                    false
                }
            }
        } else {
            true
        };
        let hashes_ok = if state.paused_hashes.is_empty() {
            true
        } else {
            match driver.resume_torrents(&state.paused_hashes).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(
                        downloader_id = record.id,
                        "playback throttle restore paused torrents failed: {error}"
                    );
                    false
                }
            }
        };
        if limits_ok && hashes_ok {
            self.repo
                .clear_active(state.downloader_id, now_unix)
                .await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn set_preflight_risks(&self, downloader_id: i64, risks: Vec<String>) {
        let mut guard = self
            .preflight_risks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.insert(downloader_id, risks);
    }

    fn preflight_risks_for(&self, downloader_id: i64) -> Vec<String> {
        let guard = self
            .preflight_risks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.get(&downloader_id).cloned().unwrap_or_default()
    }

    fn applied_at_set(&self, downloader_id: i64, at: Instant) {
        let mut guard = self
            .applied_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.insert(downloader_id, at);
    }

    fn applied_at_remove(&self, downloader_id: i64) {
        let mut guard = self
            .applied_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(&downloader_id);
    }

    fn applied_at_get(&self, downloader_id: i64) -> Option<Instant> {
        let guard = self
            .applied_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.get(&downloader_id).copied()
    }

    fn applied_at_contains(&self, downloader_id: i64) -> bool {
        self.applied_at_get(downloader_id).is_some()
    }
}

fn newly_paused_is_empty(hashes: &[String]) -> bool {
    hashes.is_empty()
}

fn kind_label(kind: DownloaderKind) -> &'static str {
    match kind {
        DownloaderKind::Qbittorrent => "qbittorrent",
        DownloaderKind::Transmission => "transmission",
    }
}

fn effective_original_upload_bytes(state: &PlaybackThrottleState) -> u64 {
    if state.orig_up_limit_enabled.unwrap_or(false) {
        raw_original_upload_bytes(state)
    } else {
        0
    }
}

fn raw_original_upload_bytes(state: &PlaybackThrottleState) -> u64 {
    u64::try_from(state.orig_up_limit_bytes.unwrap_or(0).max(0)).unwrap_or(0)
}

fn summarize_sessions(sessions: &[PlaybackSessionSnapshot]) -> (usize, usize, u64) {
    let mut wan_sessions = 0usize;
    let mut lan_sessions = 0usize;
    let mut wan_total = 0u64;
    for session in sessions {
        if session.is_lan {
            lan_sessions += 1;
        } else {
            wan_sessions += 1;
            wan_total = wan_total.saturating_add(effective_bitrate(session.bitrate_bps));
        }
    }
    (wan_sessions, lan_sessions, wan_total)
}

fn effective_bitrate(bitrate_bps: Option<u64>) -> u64 {
    match bitrate_bps {
        Some(value) if value > 0 => value,
        _ => DEFAULT_WAN_BITRATE_BPS,
    }
}

fn wan_reserved_kbps(bitrates: &[Option<u64>], safety_factor: f64) -> i64 {
    let sum: u64 = bitrates.iter().fold(0u64, |acc, bitrate| {
        acc.saturating_add(effective_bitrate(*bitrate))
    });
    let reserved = (sum as f64 / 8192.0 * safety_factor).ceil();
    if !reserved.is_finite() {
        return i64::MAX;
    }
    if reserved >= i64::MAX as f64 {
        i64::MAX
    } else if reserved <= 0.0 {
        0
    } else {
        reserved as i64
    }
}

/// 供测试直接验证的预检风险码常量。
#[allow(dead_code)]
pub(crate) const RISK_QB_UTP_RATE: &str = "qb_utp_rate_not_limited";
#[allow(dead_code)]
pub(crate) const RISK_QB_TCP_OVERHEAD: &str = "qb_tcp_overhead_not_limited";
#[allow(dead_code)]
pub(crate) const RISK_TR_ALT_SPEED: &str = "tr_alt_speed_enabled";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_kbps_uses_safety_factor_and_fallback() {
        assert_eq!(wan_reserved_kbps(&[Some(12_000_000)], 1.5), 2198);
        assert_eq!(wan_reserved_kbps(&[None], 1.5), 2198);
        assert_eq!(
            wan_reserved_kbps(&[Some(8_000_000), Some(4_000_000)], 1.5),
            2198
        );
        assert_eq!(wan_reserved_kbps(&[Some(1)], 1.0), 1);
        assert_eq!(wan_reserved_kbps(&[], 1.5), 0);
    }

    #[test]
    fn session_summary_uses_effective_wan_bitrate() {
        let sessions = vec![
            PlaybackSessionSnapshot {
                session_key: "a".to_owned(),
                client_ip: "8.8.8.8".parse().expect("ip"),
                is_lan: false,
                bitrate_bps: Some(5_000_000),
            },
            PlaybackSessionSnapshot {
                session_key: "b".to_owned(),
                client_ip: "10.0.0.1".parse().expect("ip"),
                is_lan: true,
                bitrate_bps: None,
            },
        ];
        let (wan, lan, total) = summarize_sessions(&sessions);
        assert_eq!((wan, lan, total), (1, 1, 5_000_000));
    }
}
