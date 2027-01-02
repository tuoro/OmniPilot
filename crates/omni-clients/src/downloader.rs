//! 下载器驱动抽象、有界控制状态与会话缓存。
//!
//! 每份下载器身份（类型 + 规范化地址 + 账号密码）拥有：
//! - 单下载器并发信号量（上限 4）；
//! - 独立熔断器；
//! - 有界认证会话缓存（qBittorrent SID Cookie / Transmission Session-Id，
//!   TTL 30 分钟，随控制状态一起按 moka 容量 64 淘汰）。
//!
//! 控制状态只保存在内存，按身份隔离；旧身份上晚到的请求只会写回旧身份那份状态。

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use moka::sync::Cache;
use omni_core::SpeedLimit;
use omni_storage::{DownloadStatus, DownloaderKind, DownloaderRecord};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use url::Url;
use zeroize::Zeroizing;

use crate::circuit::{CircuitBreaker, CircuitBreakerConfig};
use crate::error::ClientError;
use crate::http::{DownloaderHttpResponse, HttpClient};
use crate::qbittorrent::QBittorrentClient;
use crate::redact::{redact_exact_secrets, redact_secrets_in_text, sanitize_for_log};
use crate::transmission::TransmissionClient;

/// 下载器控制状态缓存容量上限（moka）。
pub const DOWNLOADER_CONTROL_MAX_CAPACITY: u64 = 64;
/// 单个下载器并发上限。
pub const DOWNLOADER_PER_CONCURRENCY: usize = 4;
/// 认证会话缓存 TTL（30 分钟）。
pub const DOWNLOADER_SESSION_TTL: Duration = Duration::from_secs(30 * 60);
/// 单个种子最多解析的文件条目数量（响应体同时受 4 MiB 上限约束）。
pub const MAX_TORRENT_FILE_ENTRIES: usize = 10_000;
/// 单次下载器快照聚合允许的最大文件条目总数。
pub const MAX_SNAPSHOT_FILES: usize = 50_000;
/// 单次下载器快照聚合允许的最大文件路径字节总数。
pub const MAX_SNAPSHOT_PATH_BYTES: usize = 32 * 1024 * 1024;
/// 单次下载器快照拉取的外层超时硬上界（秒），防止无限卡死。
pub const MAX_SNAPSHOT_TIMEOUT_SECS: u64 = 600;

/// 下载器快照级聚合预算：累计文件条目数与路径字节数，超限立即失败。
#[derive(Debug, Clone, Default)]
pub struct SnapshotBudget {
    files: usize,
    path_bytes: usize,
}

impl SnapshotBudget {
    /// 创建空预算。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前累计文件条目数。
    #[must_use]
    pub const fn files(&self) -> usize {
        self.files
    }

    /// 当前累计路径字节数。
    #[must_use]
    pub const fn path_bytes(&self) -> usize {
        self.path_bytes
    }

    /// 累计单个种子详情的文件条目与路径字节；超限返回 [`ClientError::SnapshotLimit`]。
    pub fn try_add_detail(&mut self, detail: &TorrentDetail) -> Result<(), ClientError> {
        let file_count = detail.files.len().max(detail.raw_file_count);
        self.files = self.files.saturating_add(file_count);
        if self.files > MAX_SNAPSHOT_FILES {
            return Err(ClientError::SnapshotLimit {
                limit: "total file count",
            });
        }
        let path_bytes: usize = detail
            .files
            .iter()
            .map(|file| file.relative_path.len())
            .fold(0usize, usize::saturating_add);
        self.path_bytes = self.path_bytes.saturating_add(path_bytes);
        if self.path_bytes > MAX_SNAPSHOT_PATH_BYTES {
            return Err(ClientError::SnapshotLimit {
                limit: "total path bytes",
            });
        }
        Ok(())
    }

    /// 仅累计文件路径字节（用于流式解析阶段提前中止）。
    pub fn try_add_path_bytes(&mut self, bytes: usize) -> Result<(), ClientError> {
        self.path_bytes = self.path_bytes.saturating_add(bytes);
        if self.path_bytes > MAX_SNAPSHOT_PATH_BYTES {
            return Err(ClientError::SnapshotLimit {
                limit: "total path bytes",
            });
        }
        Ok(())
    }

    /// 累计文件条目数（用于流式解析阶段提前中止）。
    pub fn try_add_files(&mut self, files: usize) -> Result<(), ClientError> {
        self.files = self.files.saturating_add(files);
        if self.files > MAX_SNAPSHOT_FILES {
            return Err(ClientError::SnapshotLimit {
                limit: "total file count",
            });
        }
        Ok(())
    }
}

/// 下载器种子的单个文件条目（相对种子根目录的受控相对路径）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentFileEntry {
    /// 相对种子保存目录的路径（已拒绝绝对路径、`..` 与控制字符）。
    pub relative_path: String,
    /// 文件大小（字节）。
    pub size_bytes: u64,
    /// 完成进度（0.0..=1.0）。
    pub progress: f64,
    /// 是否已完成。
    pub is_complete: bool,
}

/// 下载器种子实时详情（含文件列表），覆盖下载器中全部种子。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentDetail {
    /// 统一小写十六进制 info hash。
    pub hash: String,
    /// 种子名称。
    pub name: String,
    /// 归一化状态文本。
    pub state: String,
    /// 完成进度（0.0..=1.0）。
    pub progress: f64,
    /// 种子总大小（字节）。
    pub total_size_bytes: u64,
    /// 分享率。
    pub ratio: f64,
    /// 分享率是否为“无限”（qBittorrent 以负有限值表示；对外 `ratio` 固定为 0）。
    #[serde(default)]
    pub ratio_infinite: bool,
    /// 已做种秒数。
    pub seeding_time_secs: u64,
    /// 下载器保存目录。
    pub save_path: String,
    /// 是否正在下载/校验/移动中。
    pub is_downloading: bool,
    /// 是否已完成且处于可做种状态。
    pub is_seeding: bool,
    /// 是否已完成。
    pub is_complete: bool,
    /// 文件列表（受数量与响应体上限约束）。
    pub files: Vec<TorrentFileEntry>,
    /// 下载器报告的原始文件条目总数（用于识别被清洗/截断的文件，爆炸半径不可只看清洗后列表）。
    pub raw_file_count: usize,
}

/// 将下载器返回的文件相对路径规范化为 `/` 分隔的安全相对路径。
pub(crate) fn sanitize_torrent_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        if part.chars().any(char::is_control) {
            return None;
        }
        // 拒绝 Windows 盘符/ADS 形态（第二字节为冒号）及 Windows 平台任意冒号；
        // Unix 合法文件名中的普通冒号（如 "Show: S01E02.mkv"）允许保留。
        if part.as_bytes().get(1) == Some(&b':') || (cfg!(windows) && part.contains(':')) {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}
/// 错误摘要最大字符数。
pub(crate) const MAX_ERROR_MESSAGE_CHARS: usize = 256;

struct SessionSlot {
    value: Zeroizing<String>,
    expires_at: Instant,
}

impl SessionSlot {
    fn get(&self, now: Instant) -> Option<String> {
        if now >= self.expires_at {
            return None;
        }
        Some(self.value.as_str().to_owned())
    }
}

#[derive(Default)]
struct DownloaderSessions {
    qb_cookie: Option<SessionSlot>,
    tr_session_id: Option<SessionSlot>,
    credentials_rejected: bool,
}

/// 规范化下载器基地址：去掉末尾斜杠，Transmission 去掉 `/transmission/rpc`。
#[must_use]
pub fn normalize_downloader_endpoint(kind: DownloaderKind, raw: &str) -> String {
    let parsed = Url::parse(raw).map_or_else(|_| raw.to_owned(), |url| url.to_string());
    let trimmed = parsed.trim_end_matches('/');
    if kind == DownloaderKind::Transmission {
        trimmed
            .strip_suffix("/transmission/rpc")
            .unwrap_or(trimmed)
            .to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 下载器身份：类型、规范化地址与账号密码都相同，才共用一份控制状态。
#[derive(PartialEq, Eq, Hash)]
struct DownloaderIdentity {
    kind: DownloaderKind,
    endpoint: String,
    username: Option<String>,
    password: Option<String>,
}

impl From<&DownloaderRecord> for DownloaderIdentity {
    fn from(record: &DownloaderRecord) -> Self {
        Self {
            kind: record.kind,
            endpoint: normalize_downloader_endpoint(record.kind, &record.base_url),
            username: record.username.clone(),
            password: record.password.clone(),
        }
    }
}

impl fmt::Debug for DownloaderIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloaderIdentity")
            .field("kind", &self.kind)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

/// 单个下载器的控制状态：熔断器、并发信号量与有界会话缓存。
pub struct DownloaderControlState {
    /// 下载器级熔断器。
    pub breaker: CircuitBreaker,
    /// 单下载器并发信号量（容量 4）。
    pub semaphore: Arc<Semaphore>,
    sessions: Mutex<DownloaderSessions>,
    login_lock: Arc<tokio::sync::Mutex<()>>,
}

impl fmt::Debug for DownloaderControlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sessions = self.lock_sessions();
        let now = Instant::now();
        f.debug_struct("DownloaderControlState")
            .field("breaker", &self.breaker.state())
            .field("semaphore_permits", &self.semaphore.available_permits())
            .field("qb_cookie_present", &sessions.qb_cookie.is_some())
            .field(
                "qb_cookie_valid",
                &sessions
                    .qb_cookie
                    .as_ref()
                    .is_some_and(|slot| slot.get(now).is_some()),
            )
            .field("tr_session_id_present", &sessions.tr_session_id.is_some())
            .field(
                "tr_session_id_valid",
                &sessions
                    .tr_session_id
                    .as_ref()
                    .is_some_and(|slot| slot.get(now).is_some()),
            )
            .finish()
    }
}

impl DownloaderControlState {
    fn new() -> Self {
        Self {
            breaker: CircuitBreaker::new(CircuitBreakerConfig::default()),
            semaphore: Arc::new(Semaphore::new(DOWNLOADER_PER_CONCURRENCY)),
            sessions: Mutex::new(DownloaderSessions::default()),
            login_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn lock_sessions(&self) -> MutexGuard<'_, DownloaderSessions> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 读取有效的 qBittorrent Cookie（`SID=...`）；过期返回 `None` 并清除。
    #[must_use]
    pub fn qb_cookie(&self) -> Option<String> {
        let now = Instant::now();
        let mut sessions = self.lock_sessions();
        let value = sessions.qb_cookie.as_ref().and_then(|slot| slot.get(now));
        if value.is_none() && sessions.qb_cookie.is_some() {
            sessions.qb_cookie = None;
        }
        value
    }

    /// 写入 qBittorrent Cookie 并刷新 30 分钟 TTL。
    pub fn set_qb_cookie(&self, cookie: String) {
        let mut sessions = self.lock_sessions();
        sessions.qb_cookie = Some(SessionSlot {
            value: Zeroizing::new(cookie),
            expires_at: Instant::now() + DOWNLOADER_SESSION_TTL,
        });
        sessions.credentials_rejected = false;
    }

    /// 这份身份的账号密码是否刚被下载器拒绝（后台路径据此不再自动登录）。
    #[must_use]
    pub fn credentials_rejected(&self) -> bool {
        self.lock_sessions().credentials_rejected
    }

    /// 记住这份身份的账号密码刚被拒绝。
    pub fn mark_credentials_rejected(&self) {
        self.lock_sessions().credentials_rejected = true;
    }

    /// 清除“账号密码被拒绝”标记（登录成功或管理员手动操作后）。
    pub fn clear_credentials_rejected(&self) {
        self.lock_sessions().credentials_rejected = false;
    }

    /// 清除 qBittorrent Cookie（403/401 或配置变更时）。
    pub fn clear_qb_cookie(&self) {
        self.lock_sessions().qb_cookie = None;
    }

    /// 获取 qBittorrent 登录互斥锁（按身份隔离，异步 single-flight）。
    pub async fn lock_qb_login(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.login_lock).lock_owned().await
    }

    /// 读取有效的 Transmission `X-Transmission-Session-Id`。
    #[must_use]
    pub fn tr_session_id(&self) -> Option<String> {
        let now = Instant::now();
        let mut sessions = self.lock_sessions();
        let value = sessions
            .tr_session_id
            .as_ref()
            .and_then(|slot| slot.get(now));
        if value.is_none() && sessions.tr_session_id.is_some() {
            sessions.tr_session_id = None;
        }
        value
    }

    /// 写入 Transmission Session-Id 并刷新 30 分钟 TTL。
    pub fn set_tr_session_id(&self, session_id: String) {
        let mut sessions = self.lock_sessions();
        sessions.tr_session_id = Some(SessionSlot {
            value: Zeroizing::new(session_id),
            expires_at: Instant::now() + DOWNLOADER_SESSION_TTL,
        });
    }

    /// 清除 Transmission Session-Id。
    pub fn clear_tr_session_id(&self) {
        self.lock_sessions().tr_session_id = None;
    }
}

/// 按下载器身份隔离的有界控制状态缓存（moka 容量 64）。
#[derive(Debug, Clone)]
pub struct DownloaderControlRegistry {
    cache: Cache<DownloaderIdentity, Arc<DownloaderControlState>>,
}

impl DownloaderControlRegistry {
    /// 创建空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(DOWNLOADER_CONTROL_MAX_CAPACITY)
                .build(),
        }
    }

    /// 取得（或创建）这条记录所指下载器的控制状态。
    #[must_use]
    pub fn state(&self, record: &DownloaderRecord) -> Arc<DownloaderControlState> {
        self.cache
            .get_with(record.into(), || Arc::new(DownloaderControlState::new()))
    }

    /// 淘汰这条记录所指下载器的控制状态（含会话缓存与熔断状态）。
    pub fn evict(&self, record: &DownloaderRecord) {
        self.cache.invalidate(&DownloaderIdentity::from(record));
    }

    /// 清除所有下载器的“账号密码被拒绝”标记：用户的操作要真的再登录一次。
    pub fn clear_rejected(&self) {
        for (_, state) in self.cache.iter() {
            state.clear_credentials_rejected();
        }
    }

    /// 当前缓存条目数（仅测试用于验证容量上限）。
    #[cfg(test)]
    fn len(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }
}

impl Default for DownloaderControlRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 推送下载的种子来源。
#[derive(Clone)]
pub enum TorrentSource {
    /// 磁力链或 HTTP(S) 链接（本服务对 HTTP 链接会先安全拉取 `.torrent`，
    /// 驱动层的 `Link` 实际只承载磁力链）。
    Link(String),
    /// 已校验的 `.torrent` 原始字节。
    Torrent {
        /// 原始种子字节。
        bytes: Vec<u8>,
        /// 上传文件名（仅 ASCII 安全字符）。
        filename: String,
    },
}

impl fmt::Debug for TorrentSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Link(link) => f.debug_tuple("Link").field(&redact_url(link)).finish(),
            Self::Torrent { bytes, filename } => f
                .debug_struct("Torrent")
                .field("bytes_len", &bytes.len())
                .field("filename", filename)
                .finish(),
        }
    }
}

/// 添加种子请求（统一映射到 qBittorrent / Transmission 参数）。
#[derive(Debug, Clone, Default)]
pub struct AddTorrentRequest {
    /// 种子来源。
    pub source: Option<TorrentSource>,
    /// 保存路径（`download-dir` / `savepath`）。
    pub save_path: Option<String>,
    /// 分类（仅 qBittorrent）。
    pub category: Option<String>,
    /// 标签（qBittorrent 逗号拼接 / Transmission labels 数组）。
    pub tags: Vec<String>,
    /// 是否暂停添加。
    pub paused: bool,
    /// 分享率上限（qBittorrent ratioLimit / Transmission seedRatioLimit）。
    pub ratio_limit: Option<f64>,
    /// 做种时间上限（分钟，仅 qBittorrent）。
    pub seeding_time_limit: Option<u64>,
    /// 下载限速（字节/秒，0 表示不限速）。
    pub download_limit: Option<u64>,
    /// 上传限速（字节/秒，0 表示不限速）。
    pub upload_limit: Option<u64>,
}

/// 任务在下载器中的身份别名载体：主 info hash 与可选另一侧 hash。
///
/// 混合种子的 v1（40 位）与 v2（64 位）可能同时被持久化；驱动在查询/动作前
/// 会把它们归一化为 qBittorrent 的 40 位 TorrentID 并去重。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentRef {
    /// 主 info hash（40/64 位小写十六进制）。
    pub info_hash: String,
    /// 另一侧 info hash（混合种子 v1/v2 别名）。
    pub alternate_hash: Option<String>,
}

impl TorrentRef {
    /// 构造别名载体。
    #[must_use]
    pub fn new(info_hash: impl Into<String>, alternate_hash: Option<String>) -> Self {
        Self {
            info_hash: info_hash.into(),
            alternate_hash,
        }
    }

    /// 全部已知 hash（主 hash 在前，去重）。
    #[must_use]
    pub fn known_hashes(&self) -> Vec<String> {
        let mut hashes = vec![self.info_hash.clone()];
        if let Some(alternate) = self.alternate_hash.as_ref() {
            if !alternate.is_empty() && !hashes.contains(alternate) {
                hashes.push(alternate.clone());
            }
        }
        hashes
    }
}

/// 任务控制/更新请求。
#[derive(Debug, Clone, Default)]
pub struct DownloaderTaskUpdate {
    /// 下载限速（`Some(0)` 表示不限速，`None` 表示不修改）。
    pub download_limit: Option<u64>,
    /// 上传限速（`Some(0)` 表示不限速，`None` 表示不修改）。
    pub upload_limit: Option<u64>,
    /// 分类（仅 qBittorrent 支持）。
    pub category: Option<String>,
    /// 标签集合替换（qBittorrent 按与远端当前标签的差集调用 addTags/removeTags；
    /// Transmission 使用 `labels` 替换）。
    pub tags: Option<Vec<String>>,
    /// 保存路径（Transmission 使用 `torrent-set-location`）。
    pub save_path: Option<String>,
    /// 分享率上限。
    pub ratio_limit: Option<f64>,
    /// 做种时间上限（分钟，仅 qBittorrent）。
    pub seeding_time_limit: Option<u64>,
}

/// 归一化后的下载器种子进度。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloaderTorrent {
    /// 规范小写 40/64 位十六进制 info hash（qBittorrent 5.x 为 TorrentID，即优先截断 v2）。
    pub info_hash: String,
    /// qBittorrent 5.x 返回的完整 v1 infohash（可选；hybrid 匹配用）。
    pub info_hash_v1: Option<String>,
    /// qBittorrent 5.x 返回的完整 v2 infohash（可选；hybrid 匹配用）。
    pub info_hash_v2: Option<String>,
    /// 远端是否已加载真实元数据（非 `metaDL`）；未加载元数据前不可信任跨侧 `v1`/`v2` 关联。
    #[serde(default)]
    pub has_metadata: bool,
    /// 种子名称。
    pub name: String,
    /// 归一化状态。
    pub status: DownloadStatus,
    /// 进度（0.0..=1.0）。
    pub progress: f64,
    /// 下载速度（字节/秒）。
    pub download_speed: u64,
    /// 上传速度（字节/秒）。
    pub upload_speed: u64,
    /// 预计剩余秒数；未知/无限为 `None`。
    pub eta: Option<u64>,
    /// 总大小（字节）。
    pub size_bytes: u64,
    /// 已下载字节。
    pub downloaded_bytes: u64,
    /// 保存路径。
    pub save_path: String,
    /// 分类（仅 qBittorrent）。
    pub category: Option<String>,
    /// 标签。
    pub tags: Vec<String>,
    /// 分享率。
    pub ratio: f64,
    /// 分享率是否为“无限”。
    #[serde(default)]
    pub ratio_infinite: bool,
    /// 做种者数量。
    pub seeds: Option<u32>,
    /// 下载者数量。
    pub peers: Option<u32>,
    /// 添加时间（Unix 秒）。
    pub added_on: Option<i64>,
    /// 完成时间（Unix 秒）。
    pub completion_on: Option<i64>,
    /// 安全错误摘要。
    pub error: Option<String>,
    /// 下载限速（字节/秒；`None` 表示不限速）。
    pub download_limit: Option<u64>,
    /// 上传限速（字节/秒；`None` 表示不限速）。
    pub upload_limit: Option<u64>,
    /// 下载方向是否被下载器显式停传（Transmission `downloadLimited=true` 且
    /// `downloadLimit=0` 表示禁止该方向传输，与 `downloadLimited=false` 不限速不同）。
    #[serde(default)]
    pub download_limit_blocked: bool,
    /// 上传方向是否被下载器显式停传（Transmission `uploadLimited=true` 且
    /// `uploadLimit=0` 表示禁止该方向传输，与 `uploadLimited=false` 不限速不同）。
    #[serde(default)]
    pub upload_limit_blocked: bool,
}

/// 添加种子结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloaderAddOutcome {
    /// 远端返回的规范 info hash（若可得）。
    pub info_hash: Option<String>,
    /// 是否命中重复种子（幂等成功）。
    pub duplicate: bool,
    /// 种子名称（若可得）。
    pub name: Option<String>,
    /// 远端 qBittorrent 提供的 v1 info hash（若可得）。
    pub info_hash_v1: Option<String>,
    /// 远端 qBittorrent 提供的 v2 info hash（若可得）。
    pub info_hash_v2: Option<String>,
    /// 远端种子是否已加载真实元数据（非 `metaDL` 且总大小 > 0）；未加载元数据前
    /// 磁力链的双向 hash 尚未被内容校验，不可作为跨侧别名信任。
    pub has_metadata: bool,
}

/// qBittorrent 风险码：`limit_utp_rate == false`，uTP 流量不受限速约束。
pub const QB_UTP_RATE_NOT_LIMITED: &str = "qb_utp_rate_not_limited";
/// qBittorrent 风险码：`limit_tcp_overhead == false`，TCP 开销不受限速约束。
pub const QB_TCP_OVERHEAD_NOT_LIMITED: &str = "qb_tcp_overhead_not_limited";

/// 单个方向的传输快照（常规与备用两套限速）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DirectionSnapshot {
    /// 常规限速（qBittorrent preferences / Transmission speed-limit-*）。
    pub regular: SpeedLimit,
    /// 备用限速（qBittorrent alt_*_limit / Transmission alt-speed-*）。
    pub alt: SpeedLimit,
    /// 实时速度（字节/秒）。
    pub speed_bps: u64,
}

impl DirectionSnapshot {
    /// 正在生效的那一套限速。
    #[must_use]
    pub fn active(&self, alt_speed_enabled: bool) -> SpeedLimit {
        if alt_speed_enabled {
            self.alt
        } else {
            self.regular
        }
    }
}

/// 一次读取得到的传输快照：两套限速、实时速度与绕过风险。
///
/// 对账、速率校验与预检共用同一份快照，避免重复读取与额外 RPC。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TransferSnapshot {
    /// 上传方向快照。
    pub upload: DirectionSnapshot,
    /// 下载方向快照。
    pub download: DirectionSnapshot,
    /// 可能绕过限速的风险码列表。
    pub bypass_risks: Vec<String>,
    /// uTP 流量是否受速率限制（`None` 表示未知/不适用）。
    pub utp_rate_limited: Option<bool>,
    /// TCP 开销是否计入限速（`None` 表示未知/不适用）。
    pub tcp_overhead_limited: Option<bool>,
    /// 当前是否启用备用限速模式。
    pub alt_speed_enabled: bool,
}

/// 统一下载器驱动枚举。
#[derive(Debug)]
pub enum DownloaderDriver {
    /// qBittorrent WebUI API v2。
    QBittorrent(QBittorrentClient),
    /// Transmission JSON-RPC。
    Transmission(TransmissionClient),
}

impl DownloaderDriver {
    /// 由已解密下载器记录构造驱动。
    pub fn from_record(http: HttpClient, record: &DownloaderRecord) -> Result<Self, ClientError> {
        match record.kind {
            DownloaderKind::Qbittorrent => {
                Ok(Self::QBittorrent(QBittorrentClient::new(http, record)?))
            }
            DownloaderKind::Transmission => {
                Ok(Self::Transmission(TransmissionClient::new(http, record)?))
            }
        }
    }

    /// 下载器类型。
    #[must_use]
    pub const fn kind(&self) -> DownloaderKind {
        match self {
            Self::QBittorrent(_) => DownloaderKind::Qbittorrent,
            Self::Transmission(_) => DownloaderKind::Transmission,
        }
    }

    /// 构造限速检查用驱动：绕过共享熔断器，由调用方自己的退避处理失败；登录被拒后不再登录，
    /// 用户触发的操作要先清掉标记。
    pub fn from_record_without_breaker(
        http: HttpClient,
        record: &DownloaderRecord,
    ) -> Result<Self, ClientError> {
        let mut driver = Self::from_record(http, record)?;
        match &mut driver {
            Self::QBittorrent(client) => client.set_bypass_breaker(true),
            Self::Transmission(client) => client.set_bypass_breaker(true),
        }
        Ok(driver)
    }

    /// 测试连接并返回远端版本号。
    pub async fn test_connection(&self) -> Result<String, ClientError> {
        match self {
            Self::QBittorrent(client) => client.test_connection().await,
            Self::Transmission(client) => client.test_connection().await,
        }
    }

    /// 添加种子（磁力链或 `.torrent` 字节）。
    pub async fn add_torrent(
        &self,
        request: &AddTorrentRequest,
    ) -> Result<DownloaderAddOutcome, ClientError> {
        match self {
            Self::QBittorrent(client) => client.add_torrent(request).await,
            Self::Transmission(client) => client.add_torrent(request).await,
        }
    }

    /// 查询全部种子进度。
    pub async fn list_torrents(&self) -> Result<Vec<DownloaderTorrent>, ClientError> {
        match self {
            Self::QBittorrent(client) => client.list_torrents().await,
            Self::Transmission(client) => client.list_torrents().await,
        }
    }

    /// 查询全部种子实时详情与文件列表（qBittorrent 并发流式拉取文件列表，
    /// Transmission 先拉基础字段再按批拉取 files/fileStats，均受快照聚合预算约束）。
    pub async fn list_torrent_details(&self) -> Result<Vec<TorrentDetail>, ClientError> {
        match self {
            Self::QBittorrent(client) => client.list_torrent_details().await,
            Self::Transmission(client) => client.list_torrent_details().await,
        }
    }

    /// 查询单个种子实时详情；种子不存在返回 `Ok(None)`。
    pub async fn get_torrent_detail(
        &self,
        info_hash: &str,
    ) -> Result<Option<TorrentDetail>, ClientError> {
        match self {
            Self::QBittorrent(client) => client.get_torrent_detail(info_hash).await,
            Self::Transmission(client) => client.get_torrent_detail(info_hash).await,
        }
    }

    /// 解析远端当前 TorrentID；qBittorrent 在 hybrid metadata 到达后可能迁移 TorrentID。
    /// 找不到种子返回 [`ClientError::NotFound`]，绝不静默返回原 hash。
    pub async fn resolve_info_hash(&self, torrent: &TorrentRef) -> Result<String, ClientError> {
        match self {
            Self::QBittorrent(client) => client.resolve_torrent_id(torrent).await,
            Self::Transmission(_) => Ok(torrent.info_hash.clone()),
        }
    }

    /// 暂停种子；返回远端当前 TorrentID（Transmission 原样返回主 hash）。
    pub async fn pause(&self, torrent: &TorrentRef) -> Result<String, ClientError> {
        match self {
            Self::QBittorrent(client) => client.pause(torrent).await,
            Self::Transmission(client) => {
                client.pause(&torrent.info_hash).await?;
                Ok(torrent.info_hash.clone())
            }
        }
    }

    /// 恢复种子；返回远端当前 TorrentID（Transmission 原样返回主 hash）。
    pub async fn resume(&self, torrent: &TorrentRef) -> Result<String, ClientError> {
        match self {
            Self::QBittorrent(client) => client.resume(torrent).await,
            Self::Transmission(client) => {
                client.resume(&torrent.info_hash).await?;
                Ok(torrent.info_hash.clone())
            }
        }
    }

    /// 一次读取完整传输快照（常规/备用限速、速度与风险）。
    pub async fn transfer_snapshot(&self) -> Result<TransferSnapshot, ClientError> {
        match self {
            Self::QBittorrent(client) => client.transfer_snapshot().await,
            Self::Transmission(client) => client.transfer_snapshot().await,
        }
    }

    /// 一次请求更新四通道限速，顺序为常规上传、常规下载、备用上传、备用下载；`None` 表示不写。
    pub async fn set_global_transfer_limits(
        &self,
        writes: [Option<SpeedLimit>; 4],
    ) -> Result<(), ClientError> {
        match self {
            Self::QBittorrent(client) => client.set_global_transfer_limits(writes).await,
            Self::Transmission(client) => client.set_global_transfer_limits(writes).await,
        }
    }

    /// 将期望限速量化为该下载器实际可设置的有效字节/秒。
    #[must_use]
    pub fn quantize_limit(&self, desired_bytes: u64) -> u64 {
        match self {
            Self::QBittorrent(_) => QBittorrentClient::quantize_limit(desired_bytes),
            Self::Transmission(_) => TransmissionClient::quantize_limit(desired_bytes),
        }
    }

    /// 删除种子（可选同时删除本地文件）。
    pub async fn delete(
        &self,
        torrent: &TorrentRef,
        delete_files: bool,
    ) -> Result<(), ClientError> {
        match self {
            Self::QBittorrent(client) => client.delete(torrent, delete_files).await,
            Self::Transmission(client) => client.delete(&torrent.info_hash, delete_files).await,
        }
    }

    /// 更新限速/标签/分类/保存路径/分享率；返回远端当前 TorrentID。
    pub async fn update(
        &self,
        torrent: &TorrentRef,
        update: &DownloaderTaskUpdate,
    ) -> Result<String, ClientError> {
        match self {
            Self::QBittorrent(client) => client.update(torrent, update).await,
            Self::Transmission(client) => {
                client.update(&torrent.info_hash, update).await?;
                Ok(torrent.info_hash.clone())
            }
        }
    }
}

/// 将错误响应体裁剪为安全摘要（窗口预留最大 secret 长度并对齐 UTF-8 边界，避免截断 secret 前缀残留）。
pub(crate) fn sanitize_excerpt(body: &[u8], secrets: &[&str]) -> String {
    const MAX_EXCERPT_WINDOW_BYTES: usize = 64 * 1024;
    let max_secret = secrets
        .iter()
        .map(|secret| secret.len())
        .max()
        .unwrap_or(0)
        .min(16 * 1024);
    let cap = body
        .len()
        .min(MAX_EXCERPT_WINDOW_BYTES.saturating_add(max_secret));
    let text = String::from_utf8_lossy(&body[..cap]);
    let trimmed = text.trim();
    let exact = redact_exact_secrets(trimmed, secrets);
    let redacted = redact_secrets_in_text(&exact);
    let escaped = sanitize_for_log(&redacted);
    let mut message: String = escaped.chars().take(MAX_ERROR_MESSAGE_CHARS).collect();
    if escaped.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        message.push('…');
    }
    message
}

/// 由非预期 HTTP 状态码构造脱敏错误。
pub(crate) fn status_error(status: u16, body: &[u8], secrets: &[&str], label: &str) -> ClientError {
    ClientError::Status {
        status,
        message: status_message(status, body, secrets, label),
    }
}

/// 状态码加上下载器给的原因（脱敏、截断）。
pub(crate) fn status_message(status: u16, body: &[u8], secrets: &[&str], label: &str) -> String {
    let excerpt = sanitize_excerpt(body, secrets);
    if excerpt.is_empty() {
        format!("{label} returned HTTP {status}")
    } else {
        format!("{label} returned HTTP {status}: {excerpt}")
    }
}

/// 脱敏 URL 查询/片段（Debug 使用）。
pub(crate) fn redact_url(raw: &str) -> String {
    let without_fragment = raw.split_once('#').map_or(raw, |(head, _)| head);
    match without_fragment.split_once('?') {
        Some((base, _)) => format!("{base}?{}", omni_core::REDACTED),
        None => without_fragment.to_owned(),
    }
}

/// 拼接下载器相对路径并解析为绝对 URL。
pub(crate) fn endpoint_url(base_url: &str, suffix: &str) -> Result<Url, ClientError> {
    let joined = format!(
        "{}/{}",
        base_url.trim().trim_end_matches('/'),
        suffix.trim_start_matches('/')
    );
    Url::parse(&joined).map_err(|_| ClientError::Config("invalid downloader endpoint".to_owned()))
}

/// 规范 info hash（40/64 位十六进制小写）。
pub(crate) fn normalize_hash(raw: &str) -> Option<String> {
    crate::bencode::normalize_info_hash(raw)
}

/// 校验 `.torrent` 上传文件名仅包含安全 ASCII 字符。
pub(crate) fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .take(96)
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() || !trimmed.ends_with(".torrent") {
        "upload.torrent".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 解析状态码是否成功（2xx）。
pub(crate) fn is_success(response: &DownloaderHttpResponse) -> bool {
    (200..300).contains(&response.status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: i64) -> DownloaderRecord {
        DownloaderRecord {
            id,
            name: format!("mock-{id}"),
            kind: DownloaderKind::Qbittorrent,
            base_url: format!("http://127.0.0.1:{id}"),
            username: Some("admin".to_owned()),
            password: Some("secret".to_owned()),
            default_save_path: None,
            default_category: None,
            default_tags: Vec::new(),
            path_mappings: Vec::new(),
            is_default: false,
            is_active: true,
            timeout_secs: 5,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn control_registry_is_bounded_and_sessions_expire() {
        let registry = DownloaderControlRegistry::new();
        for id in 1..=100 {
            let state = registry.state(&record(id));
            state.set_qb_cookie(format!("SID=value-{id}"));
            state.set_tr_session_id(format!("tr-{id}"));
        }
        assert!(registry.len() <= DOWNLOADER_CONTROL_MAX_CAPACITY);
        assert!(
            registry.cache.policy().time_to_idle().is_none(),
            "rejected credentials must not expire while idle"
        );
        let state = registry.state(&record(100));
        assert!(state.qb_cookie().is_some());
        assert!(state.tr_session_id().is_some());
        registry.evict(&record(100));
        let fresh = registry.state(&record(100));
        assert!(fresh.qb_cookie().is_none());
        assert!(fresh.tr_session_id().is_none());
        let debug = format!("{state:?}");
        assert!(debug.contains("qb_cookie_present"));
        assert!(!debug.contains("value-100"));
        assert!(!debug.contains("tr-100"));
    }

    #[tokio::test(start_paused = true)]
    async fn session_ttl_is_thirty_minutes() {
        let state = DownloaderControlState::new();
        state.set_qb_cookie("SID=abc".to_owned());
        state.set_tr_session_id("tr-abc".to_owned());
        tokio::time::advance(DOWNLOADER_SESSION_TTL - Duration::from_secs(1)).await;
        assert!(state.qb_cookie().is_some());
        assert!(state.tr_session_id().is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(state.qb_cookie().is_none());
        assert!(state.tr_session_id().is_none());
    }

    #[test]
    fn debug_of_request_and_source_redacts_secrets() {
        let url = Url::parse("http://127.0.0.1:8080/api").expect("url");
        let headers = [("Cookie", "SID=super-secret")];
        let state = DownloaderControlState::new();
        let request = crate::http::DownloaderHttpRequest {
            downloader_id: 1,
            control: &state,
            method: crate::http::HttpMethod::Post,
            url: &url,
            headers: &headers,
            body: Some(b"password=super-secret"),
            timeout: Duration::from_secs(5),
            secrets: &["super-secret"],
            bypass_breaker: false,
            max_response_bytes: None,
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("super-secret"));
        assert!(!debug.contains("127.0.0.1"));
        assert!(debug.contains("body_len"));
        let source = TorrentSource::Link(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&passkey=secret"
                .to_owned(),
        );
        let debug = format!("{source:?}");
        assert!(!debug.contains("passkey"));
        assert!(!debug.contains("secret"));
    }

    #[test]
    fn error_excerpt_escapes_before_truncating() {
        let body = "line\n".repeat(200);
        let excerpt = sanitize_excerpt(body.as_bytes(), &[]);
        assert!(
            excerpt.chars().count() <= MAX_ERROR_MESSAGE_CHARS + 1,
            "escaped excerpt exceeded the character cap: {}",
            excerpt.chars().count()
        );
        assert!(!excerpt.contains('\n'), "{excerpt}");
        assert!(excerpt.contains("\\n"), "{excerpt}");
    }

    #[test]
    fn snapshot_budget_enforces_file_and_path_byte_limits() {
        let mut files = SnapshotBudget::new();
        files.try_add_files(MAX_SNAPSHOT_FILES).expect("at limit");
        assert!(matches!(
            files.try_add_files(1),
            Err(ClientError::SnapshotLimit {
                limit: "total file count"
            })
        ));
        let mut bytes = SnapshotBudget::new();
        bytes
            .try_add_path_bytes(MAX_SNAPSHOT_PATH_BYTES)
            .expect("at limit");
        assert!(matches!(
            bytes.try_add_path_bytes(1),
            Err(ClientError::SnapshotLimit {
                limit: "total path bytes"
            })
        ));
    }
}
