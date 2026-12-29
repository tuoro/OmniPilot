//! 有界去抖目录监控：仅监听活跃 `watch_directories` 的 `source_dir`，确认文件大小
//! 稳定后再触发 [`TransferService`]。
//!
//! 资源边界：
//! - `notify` 回调只向有界通道 `mpsc::channel(256)` 做 `try_send`，洪峰时丢弃；
//! - 去抖表最多跟踪 1024 个路径，超出后丢弃新事件；
//! - 待转移队列容量 64，由 2 个 worker 顺序消费；
//! - 单次 `scan_directory` 最多访问 2000 个目录项、深度 16，不跟随符号链接；
//! - 显式 `shutdown()` / `CancellationToken` + `Drop` 取消后台任务并释放 watcher。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::time::Instant;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use omni_storage::{StorageError, WatchDirectoryRepo, watch_paths_overlap};
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::transfer::{TransferService, is_media_file_name};

/// notify 原始事件的有界通道容量。
pub const MAX_WATCH_QUEUE: usize = 256;
/// 去抖表最多跟踪的路径数。
pub const MAX_PENDING_PATHS: usize = 1024;
/// 已入队路径的去重表上限。
pub const MAX_RECENT_PATHS: usize = 1024;
/// 待转移队列容量。
const MAX_TRANSFER_QUEUE: usize = 64;
/// 默认去抖窗口。
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_secs(2);
/// 单次扫描最多访问的目录项数。
pub const MAX_SCAN_FILES: usize = 2_000;
/// 扫描最大目录深度。
const MAX_SCAN_DEPTH: usize = 16;
/// 去抖表条目的最长存活时间（持续变化的文件最终被放弃）。
const MAX_PENDING_AGE: Duration = Duration::from_secs(600);
/// 并发消费待转移任务的 worker 数。
const TRANSFER_WORKERS: usize = 2;
/// 调度器空闲轮询上限。
const IDLE_TICK: Duration = Duration::from_millis(50);
/// 同一路径、同一大小在窗口内重复到达时视为重复通知，不再生成新记录。
const RECENT_DEDUPE_WINDOW: Duration = Duration::from_secs(10);

/// 目录监控错误。
#[derive(Debug, thiserror::Error)]
pub enum WatcherError {
    /// 监控目录不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 监控目录不可用。
    #[error("invalid watch directory: {0}")]
    InvalidDirectory(String),
    /// 内部错误。
    #[error("watcher internal error: {0}")]
    Internal(String),
}

/// 一次主动扫描的统计结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanResult {
    /// 监控目录主键。
    pub watch_directory_id: i64,
    /// 发现并尝试转移的媒体文件数。
    pub scanned: u32,
    /// 成功转移数。
    pub completed: u32,
    /// 因覆写策略跳过数。
    pub skipped: u32,
    /// 失败数（含参数/安全校验失败）。
    pub failed: u32,
    /// 是否因目录项/深度上限而截断。
    pub truncated: bool,
}

#[derive(Clone)]
struct WatchedDir {
    id: i64,
    root: PathBuf,
    target_root: PathBuf,
}

type PendingState = Arc<Mutex<HashMap<PathBuf, PendingFile>>>;
type RecentState = Arc<Mutex<HashMap<PathBuf, (Instant, u64)>>>;

/// watcher 默认停机/重载等待上限（5 秒）。
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

struct Generation {
    token: CancellationToken,
    watcher: Option<RecommendedWatcher>,
    dispatcher: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
    job_tx: mpsc::Sender<TransferJob>,
    pending: PendingState,
}

impl Generation {
    async fn shutdown(mut self, timeout: Duration) {
        self.token.cancel();
        drop(self.watcher.take());
        let deadline = Instant::now() + timeout;
        // 1) 先等 dispatcher 退出：它会把未发送的 due 路径回放进 pending，
        //    并结束 raw 事件循环。
        if let Some(mut dispatcher) = self.dispatcher.take() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!("watcher shutdown timed out; aborting dispatcher");
                dispatcher.abort();
                let _ = tokio::time::timeout(Duration::from_millis(100), dispatcher).await;
            } else if tokio::time::timeout(remaining, &mut dispatcher)
                .await
                .is_err()
            {
                tracing::warn!("watcher shutdown timed out; aborting dispatcher");
                dispatcher.abort();
                let _ = tokio::time::timeout(Duration::from_millis(100), dispatcher).await;
            }
        }
        // 2) 关闭任务发送端；worker 不再拉取新任务，但正在执行的单个 transfer_file
        //    会自然跑完并落盘，只有 shutdown_timeout 超时才 abort。
        drop(self.job_tx);
        for mut worker in self.workers.drain(..) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!("watcher shutdown timed out; aborting remaining worker");
                worker.abort();
                continue;
            }
            if tokio::time::timeout(remaining, &mut worker).await.is_err() {
                tracing::warn!("watcher shutdown timed out; aborting remaining worker");
                worker.abort();
                let _ = tokio::time::timeout(Duration::from_millis(100), worker).await;
            }
        }
    }
}

struct WatcherInner {
    watch_directories: WatchDirectoryRepo,
    transfer: TransferService,
    debounce: Duration,
    shutdown_timeout: Duration,
    reload_lock: AsyncMutex<()>,
    generation: Mutex<Option<Generation>>,
    shutdown: CancellationToken,
    recent: RecentState,
}

/// 目录监控句柄（`Clone` 共享同一后台状态）。
#[derive(Clone)]
pub struct DirectoryWatcher {
    inner: Arc<WatcherInner>,
}

impl std::fmt::Debug for DirectoryWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirectoryWatcher")
            .field("debounce", &self.inner.debounce)
            .field("shutdown", &self.inner.shutdown.is_cancelled())
            .finish()
    }
}

impl DirectoryWatcher {
    /// 创建监控句柄（不会自动启动；调用 [`Self::reload`] 或 [`Self::start`]）。
    #[must_use]
    pub fn new(
        watch_directories: WatchDirectoryRepo,
        transfer: TransferService,
        debounce: Duration,
    ) -> Self {
        Self::new_with_shutdown_timeout(
            watch_directories,
            transfer,
            debounce,
            DEFAULT_SHUTDOWN_TIMEOUT,
        )
    }

    /// 创建监控句柄并自定义停机/重载等待上限（用于测试/特殊部署）。
    #[must_use]
    pub fn new_with_shutdown_timeout(
        watch_directories: WatchDirectoryRepo,
        transfer: TransferService,
        debounce: Duration,
        shutdown_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(WatcherInner {
                watch_directories,
                transfer,
                debounce: debounce.max(Duration::from_millis(1)),
                shutdown_timeout: shutdown_timeout.max(Duration::from_millis(10)),
                reload_lock: AsyncMutex::new(()),
                generation: Mutex::new(None),
                shutdown: CancellationToken::new(),
                recent: Arc::new(Mutex::new(HashMap::new())),
            }),
        }
    }

    /// 启动（等价于首次 [`Self::reload`]）。
    pub async fn start(&self) -> Result<(), WatcherError> {
        self.reload().await
    }

    /// 重新加载活跃监控目录：串行化并取消旧一代 watcher/后台任务，迁移尚在去抖
    /// 表中的路径后按当前 `watch_directories` 建立新监控。
    pub async fn reload(&self) -> Result<(), WatcherError> {
        let _reload = self.inner.reload_lock.lock().await;
        if self.inner.shutdown.is_cancelled() {
            return Err(WatcherError::Internal("watcher is shut down".to_owned()));
        }
        let previous = {
            let mut guard = self
                .inner
                .generation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        let previous_pending = if let Some(previous) = previous {
            let pending = Arc::clone(&previous.pending);
            previous.shutdown(self.inner.shutdown_timeout).await;
            pending
        } else {
            Arc::new(Mutex::new(HashMap::new()))
        };
        let watch_dirs = self.inner.watch_directories.list_active().await?;
        // 空载惰性启动：没有活跃监控目录时不创建 notify watcher，也不拉起
        // dispatcher/worker 任务（0 线程、0 额外 RSS）；后续新增/启用目录触发
        // reload 时再即时启动。
        if watch_dirs.is_empty() {
            return Ok(());
        }
        let mut watched: Vec<WatchedDir> = Vec::with_capacity(watch_dirs.len());
        for record in watch_dirs {
            let source = record.source_dir.clone();
            let target = record.target_dir.clone();
            let resolved =
                tokio::task::spawn_blocking(move || resolve_watched_paths(&source, &target))
                    .await
                    .map_err(|error| {
                        WatcherError::Internal(format!("watcher path resolution failed: {error}"))
                    })?;
            let Some((root, target_root)) = resolved else {
                continue;
            };
            let root_text = root.to_string_lossy().into_owned();
            if watched.iter().any(|dir| {
                let existing = dir.root.to_string_lossy();
                watch_paths_overlap(&root_text, &existing)
            }) {
                tracing::warn!(
                    watch_directory_id = record.id,
                    "watch source_dir overlaps another active watch; skipped"
                );
                continue;
            }
            watched.push(WatchedDir {
                id: record.id,
                root,
                target_root,
            });
        }
        if watched.is_empty() {
            return Ok(());
        }
        let (raw_tx, mut raw_rx) = mpsc::channel::<PathBuf>(MAX_WATCH_QUEUE);
        let roots: Vec<PathBuf> = watched.iter().map(|dir| dir.root.clone()).collect();
        let (watcher, active_indices) = tokio::task::spawn_blocking(
            move || -> Result<(RecommendedWatcher, Vec<usize>), String> {
                let mut watcher =
                    notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                        let Ok(event) = result else {
                            return;
                        };
                        if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                            return;
                        }
                        for path in event.paths {
                            // 有界通道：洪峰时丢弃，绝不阻塞 notify 回调或无限积压。
                            let _ = raw_tx.try_send(path);
                        }
                    })
                    .map_err(|error| format!("notify watcher init failed: {error}"))?;
                let mut active = Vec::new();
                for (index, root) in roots.iter().enumerate() {
                    match watcher.watch(root, RecursiveMode::Recursive) {
                        Ok(()) => active.push(index),
                        Err(error) => {
                            tracing::warn!(
                                root = %root.display(),
                                "notify watch failed: {error}"
                            );
                        }
                    }
                }
                Ok((watcher, active))
            },
        )
        .await
        .map_err(|error| WatcherError::Internal(format!("watcher init task failed: {error}")))?
        .map_err(WatcherError::Internal)?;
        let active: Vec<WatchedDir> = active_indices
            .into_iter()
            .filter_map(|index| watched.get(index).cloned())
            .collect();
        if active.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let debounce = self.inner.debounce;
        let recent = Arc::clone(&self.inner.recent);
        let drained: Vec<(PathBuf, PendingFile)> = {
            let mut map = previous_pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.drain().collect()
        };
        let mut migrated = HashMap::new();
        for (path, mut entry) in drained {
            if now.duration_since(entry.first_seen) > MAX_PENDING_AGE {
                continue;
            }
            let still_active = active.iter().any(|dir| {
                dir.id == entry.watch_dir_id
                    && path.starts_with(&dir.root)
                    && !path.starts_with(&dir.target_root)
            });
            if !still_active {
                continue;
            }
            // 重载时共享 recent 已跨 generation 保留：过滤旧 generation 已派发
            // （或 worker 已完成并刷新）的同路径同大小 pending，避免新 generation
            // 重复派发产生多余 Skipped 记录。未开始执行的回流任务不受此过滤影响。
            if !entry.requeued {
                let size = match entry.size {
                    Some(size) => Some(size),
                    None => tokio::fs::metadata(&path)
                        .await
                        .ok()
                        .filter(|meta| meta.is_file())
                        .map(|meta| meta.len()),
                };
                if let Some(size) = size {
                    if recent_matches(&recent, &path, size, now) {
                        continue;
                    }
                }
            }
            entry.deadline = now + debounce;
            migrated.insert(path, entry);
        }
        let pending: PendingState = Arc::new(Mutex::new(migrated));
        let token = CancellationToken::new();
        let (job_tx, job_rx) = mpsc::channel::<TransferJob>(MAX_TRANSFER_QUEUE);
        let job_rx = Arc::new(AsyncMutex::new(job_rx));
        let mut workers: Vec<JoinHandle<()>> = Vec::with_capacity(TRANSFER_WORKERS);
        for _ in 0..TRANSFER_WORKERS {
            let rx = Arc::clone(&job_rx);
            let transfer = self.inner.transfer.clone();
            let worker_token = token.clone();
            let worker_pending = Arc::clone(&pending);
            let worker_recent = Arc::clone(&recent);
            workers.push(tokio::spawn(async move {
                loop {
                    let job = {
                        let mut guard = rx.lock().await;
                        tokio::select! {
                            biased;
                            _ = worker_token.cancelled() => {
                                requeue_buffered(&mut guard, &worker_pending, debounce);
                                break;
                            }
                            job = guard.recv() => job,
                        }
                    };
                    let Some(job) = job else {
                        break;
                    };
                    if worker_token.is_cancelled() {
                        // 尚未开始执行的新任务回流，不产生外部副作用。
                        requeue_job(&worker_pending, &job, Instant::now() + debounce);
                        let mut guard = rx.lock().await;
                        requeue_buffered(&mut guard, &worker_pending, debounce);
                        break;
                    }
                    // 持久化幂等去重：macOS FSEvents 首次启动/重启可能重放监听建立前
                    // 的已有文件事件。使用与 transfer_records.source_path 落盘一致的
                    // 规范路径 + 当前大小查询，已处理（completed/skipped/rolled_back）
                    // 则直接跳过，不调用 transfer_file、不产生任何新记录。
                    let canonical_source = match tokio::fs::canonicalize(&job.path).await {
                        Ok(canonical) => canonical.to_string_lossy().into_owned(),
                        Err(_) => job.path.to_string_lossy().into_owned(),
                    };
                    let file_size = i64::try_from(job.size).unwrap_or(i64::MAX);
                    match transfer
                        .has_handled_source(job.watch_dir_id, &canonical_source, file_size)
                        .await
                    {
                        Ok(true) => {
                            record_recent(
                                &worker_recent,
                                job.path.clone(),
                                job.size,
                                Instant::now(),
                            );
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(
                                "watcher handled-source lookup failed; proceeding: {error}"
                            );
                        }
                    }
                    let path = job.path.to_string_lossy().into_owned();
                    // 不在 select! 中取消正在执行的 transfer_file：一旦开始就必须
                    // 写完 NFO/封面并更新记录为 Completed；仅由 shutdown_timeout
                    // 的外层超时 abort 兜底。
                    let result = transfer.transfer_file(job.watch_dir_id, &path, None).await;
                    // 完成后再刷新共享 recent：10 秒去重窗口从完成时刻起算，
                    // 覆盖慢封面等长耗时转移期间到达的重复事件。
                    record_recent(&worker_recent, job.path.clone(), job.size, Instant::now());
                    if let Err(error) = result {
                        tracing::debug!("watched transfer skipped: {error}");
                    }
                    if worker_token.is_cancelled() {
                        let mut guard = rx.lock().await;
                        requeue_buffered(&mut guard, &worker_pending, debounce);
                        break;
                    }
                }
            }));
        }
        let dispatcher_token = token.clone();
        let dispatcher_dirs = active.clone();
        let dispatcher_pending = Arc::clone(&pending);
        let dispatcher_job_tx = job_tx.clone();
        let dispatcher_recent = Arc::clone(&recent);
        let dispatcher = tokio::spawn(async move {
            loop {
                let sleep_for = {
                    let map = dispatcher_pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    map.values()
                        .map(|entry| entry.deadline)
                        .min()
                        .map_or(IDLE_TICK, |deadline| {
                            deadline
                                .saturating_duration_since(Instant::now())
                                .min(IDLE_TICK)
                        })
                };
                tokio::select! {
                    biased;
                    _ = dispatcher_token.cancelled() => break,
                    raw = raw_rx.recv() => {
                        let Some(path) = raw else {
                            break;
                        };
                        let mut map = dispatcher_pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        handle_raw_event(&mut map, &dispatcher_dirs, path, debounce, Instant::now());
                    }
                    _ = tokio::time::sleep(sleep_for) => {
                        process_due(
                            &dispatcher_pending,
                            &dispatcher_recent,
                            &dispatcher_job_tx,
                            &dispatcher_token,
                            Instant::now(),
                            debounce,
                        )
                        .await;
                    }
                }
            }
        });
        let mut guard = self
            .inner
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(Generation {
            token,
            watcher: Some(watcher),
            dispatcher: Some(dispatcher),
            workers,
            job_tx,
            pending,
        });
        Ok(())
    }

    /// 显式优雅停机：与 `reload` 串行化、取消全部后台任务、释放 watcher，并在有界
    /// 超时内等待任务退出（超时则显式 abort）。停机后拒绝再 `reload`。
    pub async fn shutdown(&self) {
        let _reload = self.inner.reload_lock.lock().await;
        self.inner.shutdown.cancel();
        let generation = {
            let mut guard = self
                .inner
                .generation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(generation) = generation {
            generation.shutdown(self.inner.shutdown_timeout).await;
        }
        self.inner
            .recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// 是否已进入停机状态。
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.inner.shutdown.is_cancelled()
    }

    /// 是否持有已启动的监控 generation（空载惰性启动时为 `false`）。
    #[doc(hidden)]
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.inner
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// 一次性有界扫描指定监控目录的存量媒体文件并逐个转移。
    pub async fn scan_directory(&self, watch_dir_id: i64) -> Result<ScanResult, WatcherError> {
        let record = self
            .inner
            .watch_directories
            .get_by_id(watch_dir_id)
            .await?
            .ok_or_else(|| WatcherError::NotFound("watch directory not found".to_owned()))?;
        if watch_paths_overlap(&record.source_dir, &record.target_dir) {
            return Err(WatcherError::InvalidDirectory(
                "source_dir and target_dir must not overlap".to_owned(),
            ));
        }
        let source_dir = record.source_dir.clone();
        let root = tokio::task::spawn_blocking(move || -> Result<PathBuf, WatcherError> {
            let root = std::fs::canonicalize(&source_dir).map_err(|error| {
                WatcherError::InvalidDirectory(format!(
                    "source_dir is not accessible: {}",
                    error.kind()
                ))
            })?;
            if !root.is_dir() {
                return Err(WatcherError::InvalidDirectory(
                    "source_dir is not a directory".to_owned(),
                ));
            }
            Ok(root)
        })
        .await
        .map_err(|error| WatcherError::Internal(format!("scan root task failed: {error}")))??;
        let (files, truncated) = collect_media_files(&root).await;
        let mut result = ScanResult {
            watch_directory_id: watch_dir_id,
            scanned: 0,
            completed: 0,
            skipped: 0,
            failed: 0,
            truncated,
        };
        for file in files {
            result.scanned = result.scanned.saturating_add(1);
            let path = file.to_string_lossy().into_owned();
            match self
                .inner
                .transfer
                .transfer_file(watch_dir_id, &path, None)
                .await
            {
                Ok(record) => match record.status {
                    omni_storage::TransferStatus::Completed => {
                        result.completed = result.completed.saturating_add(1);
                    }
                    omni_storage::TransferStatus::Skipped => {
                        result.skipped = result.skipped.saturating_add(1);
                    }
                    _ => {
                        result.failed = result.failed.saturating_add(1);
                    }
                },
                Err(_) => {
                    result.failed = result.failed.saturating_add(1);
                }
            }
        }
        Ok(result)
    }
}

impl Drop for WatcherInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        let generation = {
            let mut guard = self
                .generation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(generation) = generation {
            generation.token.cancel();
            // 显式释放 notify watcher；JoinHandle 被丢弃后任务会在下一个取消点退出。
            drop(generation.watcher);
            drop(generation.dispatcher);
            drop(generation.workers);
            drop(generation.job_tx);
        }
    }
}

struct TransferJob {
    watch_dir_id: i64,
    path: PathBuf,
    size: u64,
}

struct PendingFile {
    watch_dir_id: i64,
    deadline: Instant,
    size: Option<u64>,
    first_seen: Instant,
    /// 由取消的 worker 从未开始执行的队列任务回流而来，重载迁移时不得被
    /// recent 去重误过滤，否则未开始的任务会丢失。
    requeued: bool,
}

fn resolve_watched_paths(source: &str, target: &str) -> Option<(PathBuf, PathBuf)> {
    if watch_paths_overlap(source, target) {
        tracing::warn!("watch source_dir and target_dir overlap; skipped");
        return None;
    }
    let root = match std::fs::canonicalize(source) {
        Ok(root) if root.is_dir() => root,
        Ok(_) => {
            tracing::warn!("watch source_dir is not a directory; skipped");
            return None;
        }
        Err(error) => {
            tracing::warn!(
                "watch source_dir is not accessible ({}); skipped",
                error.kind()
            );
            return None;
        }
    };
    let target_root = std::fs::canonicalize(target).unwrap_or_else(|_| PathBuf::from(target));
    if root.starts_with(&target_root) || target_root.starts_with(&root) {
        tracing::warn!("watch source_dir and target_dir overlap after canonicalize; skipped");
        return None;
    }
    Some((root, target_root))
}

fn requeue_job(pending: &PendingState, job: &TransferJob, deadline: Instant) {
    let mut map = pending.lock().unwrap_or_else(PoisonError::into_inner);
    if map.len() >= MAX_PENDING_PATHS {
        return;
    }
    map.entry(job.path.clone()).or_insert_with(|| PendingFile {
        watch_dir_id: job.watch_dir_id,
        deadline,
        size: None,
        first_seen: Instant::now(),
        requeued: true,
    });
}

fn requeue_buffered(
    rx: &mut mpsc::Receiver<TransferJob>,
    pending: &PendingState,
    debounce: Duration,
) {
    let deadline = Instant::now() + debounce;
    while let Ok(job) = rx.try_recv() {
        requeue_job(pending, &job, deadline);
    }
}

fn handle_raw_event(
    pending: &mut HashMap<PathBuf, PendingFile>,
    dirs: &[WatchedDir],
    path: PathBuf,
    debounce: Duration,
    now: Instant,
) {
    let Some(dir) = match_dir(dirs, &path) else {
        return;
    };
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    if !is_media_file_name(file_name) {
        return;
    }
    if let Some(existing) = pending.get_mut(&path) {
        existing.deadline = now + debounce;
        return;
    }
    if pending.len() >= MAX_PENDING_PATHS {
        return;
    }
    pending.insert(
        path,
        PendingFile {
            watch_dir_id: dir.id,
            deadline: now + debounce,
            size: None,
            first_seen: now,
            requeued: false,
        },
    );
}

fn match_dir<'a>(dirs: &'a [WatchedDir], path: &Path) -> Option<&'a WatchedDir> {
    // 全局排除：落在任一活跃规则 target_dir 子树下的路径绝不触发转移，
    // 即使它同时位于另一条规则的 source_dir 内。
    if dirs.iter().any(|dir| path.starts_with(&dir.target_root)) {
        return None;
    }
    let mut best: Option<&WatchedDir> = None;
    for dir in dirs {
        if path.starts_with(&dir.root)
            && best
                .is_none_or(|current| dir.root.as_os_str().len() > current.root.as_os_str().len())
        {
            best = Some(dir);
        }
    }
    best
}

async fn process_due(
    pending: &PendingState,
    recent: &RecentState,
    job_tx: &mpsc::Sender<TransferJob>,
    token: &CancellationToken,
    now: Instant,
    debounce: Duration,
) {
    // 过期去重表项先清理，保证表有界（跨 generation 共享，仅 shutdown 清空）。
    prune_recent(recent, now);
    let due: Vec<(PathBuf, PendingFile)> = {
        let mut map = pending.lock().unwrap_or_else(PoisonError::into_inner);
        let keys: Vec<PathBuf> = map
            .iter()
            .filter(|(_, entry)| {
                entry.deadline <= now || now.duration_since(entry.first_seen) > MAX_PENDING_AGE
            })
            .map(|(path, _)| path.clone())
            .collect();
        keys.into_iter()
            .filter_map(|path| map.remove(&path).map(|entry| (path, entry)))
            .collect()
    };
    for (path, mut entry) in due {
        if token.is_cancelled() {
            requeue_pending_entry(pending, path, entry);
            continue;
        }
        if now.duration_since(entry.first_seen) > MAX_PENDING_AGE {
            continue;
        }
        let metadata_result = tokio::fs::metadata(&path).await;
        if token.is_cancelled() {
            // metadata().await 期间收到停机/重载：保留路径给新 generation，
            // 不向可能已关闭的任务通道发送。
            requeue_pending_entry(pending, path, entry);
            continue;
        }
        let metadata = match metadata_result {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_file() {
            continue;
        }
        let size = metadata.len();
        if size == 0 {
            // 0 字节文件直接丢弃本次 pending，等待后续真实数据写入触发新的 Modify
            // 事件后再进入去抖；避免空文件每 50ms 重插占满队列致盲监控。
            continue;
        }
        match entry.size {
            Some(previous) if previous == size => {
                // 同一路径在去重窗口内以相同大小再次稳定：视为重复事件（如元数据修改通知），
                // 不重复生成转移记录。
                if !entry.requeued && recent_matches(recent, &path, size, now) {
                    continue;
                }
                if token.is_cancelled() {
                    requeue_pending_entry(pending, path, entry);
                    continue;
                }
                if job_tx
                    .try_send(TransferJob {
                        watch_dir_id: entry.watch_dir_id,
                        path: path.clone(),
                        size,
                    })
                    .is_ok()
                {
                    record_recent(recent, path, size, now);
                } else {
                    // 任务队列满：保留下次再试，不静默丢失。
                    entry.deadline = now + debounce;
                    requeue_pending_entry(pending, path, entry);
                }
            }
            _ => {
                entry.size = Some(size);
                entry.deadline = now + IDLE_TICK;
                requeue_pending_entry(pending, path, entry);
            }
        }
    }
}

fn requeue_pending_entry(pending: &PendingState, path: PathBuf, entry: PendingFile) {
    let mut map = pending.lock().unwrap_or_else(PoisonError::into_inner);
    if map.len() < MAX_PENDING_PATHS {
        map.insert(path, entry);
    }
}

fn prune_recent(recent: &RecentState, now: Instant) {
    let mut map = recent.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, (seen_at, _)| now.saturating_duration_since(*seen_at) < RECENT_DEDUPE_WINDOW);
}

fn recent_matches(recent: &RecentState, path: &Path, size: u64, now: Instant) -> bool {
    let map = recent.lock().unwrap_or_else(PoisonError::into_inner);
    map.get(path).is_some_and(|(seen_at, seen_size)| {
        *seen_size == size && now.saturating_duration_since(*seen_at) < RECENT_DEDUPE_WINDOW
    })
}

fn record_recent(recent: &RecentState, path: PathBuf, size: u64, now: Instant) {
    let mut map = recent.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, (seen_at, _)| now.saturating_duration_since(*seen_at) < RECENT_DEDUPE_WINDOW);
    if !map.contains_key(&path) && map.len() >= MAX_RECENT_PATHS {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, (seen_at, _))| *seen_at)
            .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(path, (now, size));
}

async fn collect_media_files(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut files: Vec<PathBuf> = Vec::new();
    let mut visited: usize = 0;
    let mut truncated = false;
    while let Some((directory, depth)) = stack.pop() {
        if depth > MAX_SCAN_DEPTH {
            truncated = true;
            continue;
        }
        let mut entries = match tokio::fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => break,
            };
            visited = visited.saturating_add(1);
            if visited > MAX_SCAN_FILES {
                truncated = true;
                break;
            }
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                // 不跟随符号链接，避免目录炸弹与逃逸。
                continue;
            }
            let path = entry.path();
            if !path.starts_with(root) {
                continue;
            }
            if path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            {
                continue;
            }
            if file_type.is_dir() {
                stack.push((path, depth + 1));
            } else if file_type.is_file() {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    if is_media_file_name(name) {
                        files.push(path);
                    }
                }
            }
        }
        if visited > MAX_SCAN_FILES {
            break;
        }
    }
    files.sort();
    (files, truncated)
}

#[cfg(test)]
mod tests {
    use super::{WatchedDir, match_dir};
    use std::path::Path;

    #[test]
    fn match_dir_skips_paths_inside_any_target_subtree() {
        let dirs = vec![
            WatchedDir {
                id: 1,
                root: Path::new("/media/source").to_path_buf(),
                target_root: Path::new("/media/other/out").to_path_buf(),
            },
            WatchedDir {
                id: 2,
                root: Path::new("/media/other").to_path_buf(),
                target_root: Path::new("/media/other-target").to_path_buf(),
            },
        ];
        assert!(match_dir(&dirs, Path::new("/media/source/movie.mkv")).is_some());
        // 命中规则 1 的 target 子树时全局排除，即使同时位于规则 2 的 source 下。
        assert!(match_dir(&dirs, Path::new("/media/other/out/movie.mkv")).is_none());
        assert!(match_dir(&dirs, Path::new("/media/other/out")).is_none());
        assert!(match_dir(&dirs, Path::new("/media/other/show.mkv")).is_some());
        assert!(match_dir(&dirs, Path::new("/media/other-target/show.mkv")).is_none());
    }
}
