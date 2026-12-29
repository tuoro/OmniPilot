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
use omni_storage::{StorageError, WatchDirectoryRepo};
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
}

struct Generation {
    token: CancellationToken,
    watcher: Option<RecommendedWatcher>,
    handles: Vec<JoinHandle<()>>,
}

impl Generation {
    async fn shutdown(self) {
        self.token.cancel();
        drop(self.watcher);
        for handle in self.handles {
            let _ = handle.await;
        }
    }
}

struct WatcherInner {
    watch_directories: WatchDirectoryRepo,
    transfer: TransferService,
    debounce: Duration,
    reload_lock: AsyncMutex<()>,
    generation: Mutex<Option<Generation>>,
    shutdown: CancellationToken,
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
        Self {
            inner: Arc::new(WatcherInner {
                watch_directories,
                transfer,
                debounce: debounce.max(Duration::from_millis(1)),
                reload_lock: AsyncMutex::new(()),
                generation: Mutex::new(None),
                shutdown: CancellationToken::new(),
            }),
        }
    }

    /// 启动（等价于首次 [`Self::reload`]）。
    pub async fn start(&self) -> Result<(), WatcherError> {
        self.reload().await
    }

    /// 重新加载活跃监控目录：取消并回收旧一代 watcher 与后台任务，再按当前
    /// `watch_directories` 建立新监控。
    pub async fn reload(&self) -> Result<(), WatcherError> {
        let _reload = self.inner.reload_lock.lock().await;
        let previous = {
            let mut guard = self
                .inner
                .generation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(previous) = previous {
            previous.shutdown().await;
        }
        let watch_dirs = self.inner.watch_directories.list_active().await?;
        let mut watched: Vec<WatchedDir> = Vec::with_capacity(watch_dirs.len());
        for record in watch_dirs {
            match std::fs::canonicalize(&record.source_dir) {
                Ok(root) if root.is_dir() => watched.push(WatchedDir {
                    id: record.id,
                    root,
                }),
                Ok(_) => {
                    tracing::warn!(
                        watch_directory_id = record.id,
                        "watch source_dir is not a directory; skipped"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        watch_directory_id = record.id,
                        "watch source_dir is not accessible ({}); skipped",
                        error.kind()
                    );
                }
            }
        }
        if watched.is_empty() {
            return Ok(());
        }
        let (raw_tx, mut raw_rx) = mpsc::channel::<PathBuf>(MAX_WATCH_QUEUE);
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
            .map_err(|error| {
                WatcherError::Internal(format!("notify watcher init failed: {error}"))
            })?;
        let mut active: Vec<WatchedDir> = Vec::with_capacity(watched.len());
        for dir in watched {
            match watcher.watch(&dir.root, RecursiveMode::Recursive) {
                Ok(()) => active.push(dir),
                Err(error) => {
                    tracing::warn!(watch_directory_id = dir.id, "notify watch failed: {error}");
                }
            }
        }
        if active.is_empty() {
            return Ok(());
        }
        let token = self.inner.shutdown.child_token();
        let (job_tx, job_rx) = mpsc::channel::<TransferJob>(MAX_TRANSFER_QUEUE);
        let job_rx = Arc::new(AsyncMutex::new(job_rx));
        let mut handles = Vec::with_capacity(TRANSFER_WORKERS + 1);
        for _ in 0..TRANSFER_WORKERS {
            let rx = Arc::clone(&job_rx);
            let transfer = self.inner.transfer.clone();
            let worker_token = token.clone();
            handles.push(tokio::spawn(async move {
                loop {
                    let job = tokio::select! {
                        biased;
                        _ = worker_token.cancelled() => break,
                        job = next_job(&rx) => job,
                    };
                    let Some(job) = job else {
                        break;
                    };
                    let path = job.path.to_string_lossy().into_owned();
                    if let Err(error) = transfer.transfer_file(job.watch_dir_id, &path, None).await
                    {
                        tracing::debug!("watched transfer skipped: {error}");
                    }
                }
            }));
        }
        let debounce = self.inner.debounce;
        let dispatcher_token = token.clone();
        let dispatcher_dirs = active.clone();
        handles.push(tokio::spawn(async move {
            let mut pending: HashMap<PathBuf, PendingFile> = HashMap::new();
            let mut recent: HashMap<PathBuf, (Instant, u64)> = HashMap::new();
            loop {
                let now = Instant::now();
                let next_deadline = pending.values().map(|entry| entry.deadline).min();
                let sleep_for = next_deadline
                    .map(|deadline| deadline.saturating_duration_since(now))
                    .unwrap_or(IDLE_TICK)
                    .min(IDLE_TICK)
                    .max(Duration::from_millis(1));
                tokio::select! {
                    biased;
                    _ = dispatcher_token.cancelled() => break,
                    raw = raw_rx.recv() => {
                        let Some(path) = raw else {
                            break;
                        };
                        handle_raw_event(
                            &mut pending,
                            &dispatcher_dirs,
                            path,
                            debounce,
                            Instant::now(),
                        );
                    }
                    _ = tokio::time::sleep(sleep_for) => {
                        process_due(
                            &mut pending,
                            &mut recent,
                            &job_tx,
                            &dispatcher_token,
                            Instant::now(),
                        )
                        .await;
                    }
                }
            }
        }));
        let mut guard = self
            .inner
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(Generation {
            token,
            watcher: Some(watcher),
            handles,
        });
        Ok(())
    }

    /// 显式优雅停机：取消全部后台任务、释放 watcher 并等待任务退出。
    pub async fn shutdown(&self) {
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
            generation.shutdown().await;
        }
    }

    /// 是否已进入停机状态。
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.inner.shutdown.is_cancelled()
    }

    /// 一次性有界扫描指定监控目录的存量媒体文件并逐个转移。
    pub async fn scan_directory(&self, watch_dir_id: i64) -> Result<ScanResult, WatcherError> {
        let record = self
            .inner
            .watch_directories
            .get_by_id(watch_dir_id)
            .await?
            .ok_or_else(|| WatcherError::NotFound("watch directory not found".to_owned()))?;
        let root = std::fs::canonicalize(&record.source_dir).map_err(|error| {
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
            drop(generation.handles);
        }
    }
}

struct TransferJob {
    watch_dir_id: i64,
    path: PathBuf,
}

struct PendingFile {
    watch_dir_id: i64,
    deadline: Instant,
    size: Option<u64>,
    first_seen: Instant,
}

async fn next_job(rx: &Arc<AsyncMutex<mpsc::Receiver<TransferJob>>>) -> Option<TransferJob> {
    let mut guard = rx.lock().await;
    guard.recv().await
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
        },
    );
}

fn match_dir<'a>(dirs: &'a [WatchedDir], path: &Path) -> Option<&'a WatchedDir> {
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
    pending: &mut HashMap<PathBuf, PendingFile>,
    recent: &mut HashMap<PathBuf, (Instant, u64)>,
    job_tx: &mpsc::Sender<TransferJob>,
    token: &CancellationToken,
    now: Instant,
) {
    // 过期去重表项先清理，保证表有界。
    recent.retain(|_, (seen_at, _)| now.duration_since(*seen_at) < RECENT_DEDUPE_WINDOW);
    let due: Vec<PathBuf> = pending
        .iter()
        .filter(|(_, entry)| {
            entry.deadline <= now || now.duration_since(entry.first_seen) > MAX_PENDING_AGE
        })
        .map(|(path, _)| path.clone())
        .collect();
    for path in due {
        if token.is_cancelled() {
            return;
        }
        let Some(mut entry) = pending.remove(&path) else {
            continue;
        };
        if now.duration_since(entry.first_seen) > MAX_PENDING_AGE {
            continue;
        }
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_file() {
            continue;
        }
        let size = metadata.len();
        if size == 0 {
            entry.size = Some(0);
            entry.deadline = now + IDLE_TICK;
            pending.insert(path, entry);
            continue;
        }
        match entry.size {
            Some(previous) if previous == size => {
                // 同一路径在去重窗口内以相同大小再次稳定：视为重复事件（如元数据修改通知），
                // 不重复生成转移记录。
                if recent.get(&path).is_some_and(|(seen_at, seen_size)| {
                    *seen_size == size && now.duration_since(*seen_at) < RECENT_DEDUPE_WINDOW
                }) {
                    continue;
                }
                if job_tx
                    .try_send(TransferJob {
                        watch_dir_id: entry.watch_dir_id,
                        path: path.clone(),
                    })
                    .is_ok()
                {
                    let oldest = (recent.len() >= MAX_RECENT_PATHS)
                        .then(|| {
                            recent
                                .iter()
                                .min_by_key(|(_, (seen_at, _))| *seen_at)
                                .map(|(key, _)| key.clone())
                        })
                        .flatten();
                    if let Some(oldest) = oldest {
                        recent.remove(&oldest);
                    }
                    recent.insert(path, (now, size));
                }
            }
            _ => {
                entry.size = Some(size);
                entry.deadline = now + IDLE_TICK;
                pending.insert(path, entry);
            }
        }
    }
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
