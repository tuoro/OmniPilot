//! 安全原子文件转移引擎：hardlink / symlink / copy / move、路径边界、
//! NFO/剧集 `tvshow.nfo`/封面、媒体服务器刷新与安全回滚。
//!
//! 安全边界：
//! - `source_path` 经 `canonicalize` 后必须严格位于 `canonical(source_dir)` 之下，
//!   符号链接逃逸（如指向 `/etc/passwd`）一律拒绝；
//! - 模板插值后的每个路径段都做跨平台安全校验（拒绝 `.`/`..`、分隔符、`:`、NUL、
//!   控制字符、尾随 `.`/空格与 Windows 保留设备名）；
//! - 创建父目录时逐段拒绝符号链接并再次校验规范路径位于 `canonical(target_dir)` 内；
//! - 所有阻塞文件系统 I/O 都经 `spawn_blocking` + 有界信号量（并发 2）执行；
//! - 拷贝/移动/硬链接跨设备降级均使用同目录 `.omnipilot-tmp-<rand>` 临时文件 +
//!   `sync_all` + 原子 `rename`，RAII 守卫保证任何失败都会清理临时文件。

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fmt::{self, Debug};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use omni_clients::{HttpClient, MediaInfo, MediaScraper, MediaServerClient, ProviderKind};
use omni_core::{Event, EventBus, MediaType};
use omni_meta::{CustomWordRules, MetaInfo, recognize_path};
use omni_storage::{
    MediaServerRepo, NewTransferRecord, OverwriteMode, StorageError, TransferMode, TransferRecord,
    TransferRecordPatch, TransferRecordRepo, TransferStatus, WatchDirectoryRecord,
    WatchDirectoryRepo,
};
use tokio::sync::{Mutex as TokioMutex, Semaphore};

use crate::{nfo, scrape};

/// 阻塞文件系统操作的最大并发数（绝不超过 `max_blocking_threads(16)` 的一半，
/// 避免占满阻塞池；Argon2 登录已使用专用 OS 线程，不占用该池）。
pub const MAX_TRANSFER_CONCURRENCY: usize = 2;
/// 同时进行的回滚操作上限。
const MAX_ROLLBACK_IN_FLIGHT: usize = 64;
/// 同剧集元数据/海报写盘的进程内串行化分段数（固定内存，按 show_dir 哈希取段）。
const SHOW_METADATA_LOCK_STRIPES: usize = 128;
/// 重命名模板允许的最大路径段数。
const MAX_TEMPLATE_SEGMENTS: usize = 8;
/// 单个路径段最大字节数。
const MAX_SEGMENT_BYTES: usize = 255;
/// 允许自动/手动转移的媒体扩展名白名单（与存储层模板校验共用同一份定义）。
pub use omni_storage::MEDIA_EXTENSIONS;
/// 封面下载单请求超时。
const ARTWORK_TIMEOUT: Duration = Duration::from_secs(15);
/// 封面下载响应上限（4 MiB，与共享客户端一致）。
const ARTWORK_MAX_BYTES: usize = 4 * 1024 * 1024;
/// 清洗后单个路径段的最大字节预算（UTF-8 安全，留出模板其余变量的余量）。
const MAX_SANITIZED_COMPONENT_BYTES: usize = 200;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 转移引擎错误（参数/权限/状态类；文件操作失败会落为 `failed` 记录而非错误）。
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    /// 目标资源不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 输入不合法（字段 + 安全摘要）。
    #[error("invalid {field}: {message}")]
    InvalidInput {
        /// 字段名。
        field: &'static str,
        /// 安全摘要。
        message: String,
    },
    /// 状态冲突。
    #[error("conflict: {0}")]
    Conflict(String),
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 内部错误。
    #[error("internal error: {0}")]
    Internal(String),
}

fn invalid(field: &'static str, message: impl Into<String>) -> TransferError {
    TransferError::InvalidInput {
        field,
        message: message.into(),
    }
}

/// 转移服务：被 API 与目录监控共享。
#[derive(Clone)]
pub struct TransferService {
    watch_directories: WatchDirectoryRepo,
    transfer_records: TransferRecordRepo,
    media_servers: MediaServerRepo,
    scraper: MediaScraper,
    http: HttpClient,
    events: EventBus,
    concurrency: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashSet<i64>>>,
    show_locks: Arc<Vec<TokioMutex<()>>>,
    artwork_allow_private: bool,
}

fn show_metadata_lock_index(show_dir: &Path) -> usize {
    let mut hasher = DefaultHasher::new();
    show_dir.hash(&mut hasher);
    (hasher.finish() as usize) % SHOW_METADATA_LOCK_STRIPES
}

fn is_tvshow_nfo_file_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("tvshow.nfo"))
}

impl Debug for TransferService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TransferService")
            .field("concurrency", &MAX_TRANSFER_CONCURRENCY)
            .finish()
    }
}

impl TransferService {
    /// 构造转移服务。
    #[must_use]
    pub fn new(
        watch_directories: WatchDirectoryRepo,
        transfer_records: TransferRecordRepo,
        media_servers: MediaServerRepo,
        scraper: MediaScraper,
        http: HttpClient,
        events: EventBus,
    ) -> Self {
        Self {
            watch_directories,
            transfer_records,
            media_servers,
            scraper,
            http,
            events,
            concurrency: Arc::new(Semaphore::new(MAX_TRANSFER_CONCURRENCY)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            show_locks: Arc::new(
                (0..SHOW_METADATA_LOCK_STRIPES)
                    .map(|_| TokioMutex::new(()))
                    .collect(),
            ),
            artwork_allow_private: false,
        }
    }

    /// 仅测试夹具使用：允许封面 URL 指向回环/私网地址（生产默认严格禁止）。
    #[doc(hidden)]
    #[must_use]
    pub fn with_private_artwork_for_tests(mut self) -> Self {
        self.artwork_allow_private = true;
        self
    }

    /// 查询该监控目录下同一规范源路径与大小是否已有已处理记录。
    ///
    /// 仅供 watcher 持久化幂等去重使用；手动转移入口不受此查询影响。
    pub async fn has_handled_source(
        &self,
        watch_directory_id: i64,
        source_path: &str,
        file_size: i64,
    ) -> Result<bool, StorageError> {
        self.transfer_records
            .has_handled_source(watch_directory_id, source_path, file_size)
            .await
    }

    /// 执行一次单文件转移。
    ///
    /// 参数/安全校验失败返回 `Err`（不会创建记录）；文件系统操作失败会返回
    /// `status = failed` 的记录并发布 `TransferFailed` 事件。
    pub async fn transfer_file(
        &self,
        watch_directory_id: i64,
        source_path: &str,
        user_id: Option<i64>,
    ) -> Result<TransferRecord, TransferError> {
        let watch = self
            .watch_directories
            .get_by_id(watch_directory_id)
            .await?
            .ok_or_else(|| TransferError::NotFound("watch directory not found".to_owned()))?;
        let watch_for_paths = watch.clone();
        let source_for_paths = source_path.to_owned();
        let resolved = self
            .run_blocking(move || resolve_source(&watch_for_paths, &source_for_paths))
            .await??;

        // 本地识别 + 刮削（未配置上游或上游失败时优雅降级）。
        let mut meta = recognize_path(
            &resolved.relative_source.to_string_lossy(),
            &CustomWordRules::empty(),
        );
        if let Some(hint) = watch.media_type {
            meta.media_type = hint;
        }
        let media = self.scraper.recognize_media(&meta).await.unwrap_or(None);

        let title = resolve_title(&meta, media.as_ref());
        let year = resolve_year(&meta, media.as_ref());
        let season = meta.begin_season;
        let episode = meta.begin_episode;
        let media_type = resolve_media_type(&watch, &meta);
        let (media_source, media_id) = resolve_media_ids(&meta, media.as_ref());
        let extension = format!(".{}", resolved.extension);

        let relative_target = match watch.rename_template.as_deref() {
            Some(template) => render_template(
                template,
                &TemplateVars {
                    title: &title,
                    year,
                    season,
                    episode,
                    ext: &extension,
                },
            )?,
            None => {
                let stem = Path::new(&resolved.file_name)
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .unwrap_or(&resolved.file_name);
                let suffix_len = resolved.extension.len().saturating_add(1);
                let budget = MAX_SANITIZED_COMPONENT_BYTES.saturating_sub(suffix_len);
                let sanitized_stem = sanitize_component_with_budget(stem, budget);
                let sanitized = format!("{sanitized_stem}.{}", resolved.extension);
                validate_path_segment(&sanitized, "target_path")?;
                sanitized
            }
        };
        let target_abs = resolved.target_root.join(&relative_target);
        if target_abs == resolved.canonical_source {
            return Err(invalid(
                "target_path",
                "target resolves to the source file itself",
            ));
        }
        let target_extension = target_abs
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !MEDIA_EXTENSIONS.contains(&target_extension.as_str()) {
            return Err(invalid(
                "rename_template",
                "target file extension must be a media extension",
            ));
        }
        let parent_rel = Path::new(&relative_target)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();

        let record = self
            .transfer_records
            .create(&NewTransferRecord {
                user_id,
                watch_directory_id: Some(watch.id),
                source_path: resolved.canonical_source.to_string_lossy().into_owned(),
                target_path: target_abs.to_string_lossy().into_owned(),
                transfer_mode: watch.transfer_mode,
                status: TransferStatus::Pending,
                media_type,
                media_source: media_source.clone(),
                media_id: media_id.clone(),
                title: Some(title.clone()),
                year,
                season,
                episode,
                file_size: resolved.file_size,
                nfo_written: false,
                artwork_written: false,
                error_message: None,
            })
            .await?;

        let op = FileOp {
            source: resolved.canonical_source.clone(),
            target: target_abs.clone(),
            target_root: resolved.target_root.clone(),
            parent_rel,
            mode: watch.transfer_mode,
            overwrite: watch.overwrite_mode,
            source_size: resolved.file_size,
        };
        let outcome = self.run_blocking(move || perform_transfer(&op)).await?;
        match outcome {
            Ok(FileOutcome::Skipped) => {
                let updated = self
                    .transfer_records
                    .update(
                        record.id,
                        &TransferRecordPatch {
                            status: Some(TransferStatus::Skipped),
                            ..TransferRecordPatch::default()
                        },
                    )
                    .await?
                    .ok_or_else(|| {
                        TransferError::Internal("transfer record vanished".to_owned())
                    })?;
                Ok(updated)
            }
            Err(message) => {
                let updated = self
                    .transfer_records
                    .update(
                        record.id,
                        &TransferRecordPatch {
                            status: Some(TransferStatus::Failed),
                            error_message: Some(Some(message)),
                            ..TransferRecordPatch::default()
                        },
                    )
                    .await?
                    .ok_or_else(|| {
                        TransferError::Internal("transfer record vanished".to_owned())
                    })?;
                self.events
                    .publish(Event::transfer_failed(record.id, Some(watch.id)));
                Ok(updated)
            }
            Ok(FileOutcome::Completed) => {
                let is_tv =
                    media_type == Some(MediaType::Tv) || season.is_some() || episode.is_some();
                let show_dir = (is_tv && (watch.scrape_nfo || watch.download_artwork))
                    .then(|| scrape::derive_show_dir(&resolved.target_root, &target_abs))
                    .flatten();
                // 目标视频若恰好名为 `tvshow.<ext>`（大小写变体在大小写不敏感文件系统上
                // 同样命中），单集 NFO 与剧集级 `tvshow.nfo` 会落到同一路径；此时保留
                // 剧集级元数据语义。直接位于目标根目录的剧集同样禁止写根级 `tvshow.nfo`。
                let episode_nfo_path = nfo::nfo_path_for(&target_abs);
                let episode_nfo_collides = match show_dir.as_deref() {
                    Some(dir) => {
                        episode_nfo_path.parent() == Some(dir)
                            && is_tvshow_nfo_file_name(&episode_nfo_path)
                    }
                    None => is_tv && is_tvshow_nfo_file_name(&episode_nfo_path),
                };
                let mut nfo_written = false;
                if watch.scrape_nfo {
                    if episode_nfo_collides {
                        tracing::warn!(
                            "episode NFO path collides with tvshow.nfo; skipping episode NFO"
                        );
                    } else {
                        nfo_written = self
                            .write_nfo(
                                &target_abs,
                                &resolved.target_root,
                                &meta,
                                media.as_ref(),
                                season,
                                episode,
                            )
                            .await;
                    }
                }
                // 同一剧集的 tvshow.nfo/海报写盘在进程内串行化，避免并发分集同时通过
                // “尚未存在”检查而重复下载或覆盖刚写入的共享文件。
                let show_guard = match show_dir.as_deref() {
                    Some(show_dir) => Some(
                        self.show_locks[show_metadata_lock_index(show_dir)]
                            .lock()
                            .await,
                    ),
                    None => None,
                };
                if watch.scrape_nfo && is_tv {
                    self.write_tvshow_nfo(
                        &target_abs,
                        &resolved.target_root,
                        &meta,
                        media.as_ref(),
                    )
                    .await;
                }
                let mut artwork_written = false;
                if watch.download_artwork {
                    artwork_written = self
                        .download_artwork(&target_abs, &resolved.target_root, media.as_ref(), is_tv)
                        .await;
                }
                drop(show_guard);
                let updated = self
                    .transfer_records
                    .update(
                        record.id,
                        &TransferRecordPatch {
                            status: Some(TransferStatus::Completed),
                            media_type: Some(media_type),
                            media_source: Some(media_source),
                            media_id: Some(media_id),
                            title: Some(Some(title)),
                            year: Some(year),
                            season: Some(season),
                            episode: Some(episode),
                            file_size: Some(resolved.file_size),
                            nfo_written: Some(nfo_written),
                            artwork_written: Some(artwork_written),
                            error_message: Some(None),
                            ..TransferRecordPatch::default()
                        },
                    )
                    .await?
                    .ok_or_else(|| {
                        TransferError::Internal("transfer record vanished".to_owned())
                    })?;
                if watch.auto_refresh_media_servers {
                    self.refresh_media_servers().await;
                }
                self.events
                    .publish(Event::transfer_completed(record.id, Some(watch.id)));
                Ok(updated)
            }
        }
    }

    /// 安全回滚一条已完成的转移记录。
    ///
    /// - `hardlink` / `symlink` / `copy`：仅删除仍位于 `target_dir` 内的目标文件；
    /// - `move`：将目标文件原子移回原源路径（跨设备时降级为拷贝 + rename 后删目标）；
    /// - 目标或源路径越界、监控目录已删除、记录不是 `completed` 时返回冲突错误。
    pub async fn rollback_transfer(&self, record_id: i64) -> Result<TransferRecord, TransferError> {
        let _guard = InFlightGuard::try_enter(
            Arc::clone(&self.in_flight),
            record_id,
            MAX_ROLLBACK_IN_FLIGHT,
        )?;
        let record = self
            .transfer_records
            .get_by_id(record_id)
            .await?
            .ok_or_else(|| TransferError::NotFound("transfer record not found".to_owned()))?;
        if record.status != TransferStatus::Completed {
            return Err(TransferError::Conflict(
                "only completed transfers can be rolled back".to_owned(),
            ));
        }
        let watch_id = record
            .watch_directory_id
            .ok_or_else(|| TransferError::Conflict("watch directory is unavailable".to_owned()))?;
        let watch = self
            .watch_directories
            .get_by_id(watch_id)
            .await?
            .ok_or_else(|| TransferError::Conflict("watch directory is unavailable".to_owned()))?;
        let record_for_op = record.clone();
        let watch_for_op = watch.clone();
        let outcome = self
            .run_blocking(move || rollback_files(&record_for_op, &watch_for_op))
            .await?;
        match outcome {
            Ok(()) => {}
            Err(RollbackFailure::Conflict(message)) => {
                return Err(TransferError::Conflict(message));
            }
            Err(RollbackFailure::Io(message)) => return Err(TransferError::Internal(message)),
        }
        let updated = self
            .transfer_records
            .update(
                record_id,
                &TransferRecordPatch {
                    status: Some(TransferStatus::RolledBack),
                    error_message: Some(None),
                    ..TransferRecordPatch::default()
                },
            )
            .await?
            .ok_or_else(|| TransferError::Internal("transfer record vanished".to_owned()))?;
        self.events
            .publish(Event::transfer_rolled_back(record_id, Some(watch_id)));
        Ok(updated)
    }

    async fn write_nfo(
        &self,
        target: &Path,
        target_root: &Path,
        meta: &MetaInfo,
        media: Option<&MediaInfo>,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> bool {
        let bytes = match nfo::build_nfo_xml(meta, media, season, episode) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!("nfo build failed: {error}");
                return false;
            }
        };
        let path = nfo::nfo_path_for(target);
        if path == target {
            tracing::warn!("refusing to overwrite the transferred media file with NFO");
            return false;
        }
        let root = target_root.to_path_buf();
        let result = self
            .run_blocking(move || scrape::write_file_sync(&root, &path, &bytes))
            .await;
        match result {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!("nfo write failed: {error}");
                false
            }
            Err(error) => {
                tracing::warn!("nfo write task failed: {error}");
                false
            }
        }
    }

    /// 剧集转移后按共享安全规则补写 `show_dir/tvshow.nfo`：
    /// - 直接位于目标根目录的剧集不写剧集级文件；
    /// - 已存在（含用户编辑）时不覆盖，符号链接/非普通文件等不安全目标直接拒绝；
    /// - 写入复用 fd-relative 原子写盘，不跟随中间目录或目标符号链接。
    async fn write_tvshow_nfo(
        &self,
        target: &Path,
        target_root: &Path,
        meta: &MetaInfo,
        media: Option<&MediaInfo>,
    ) {
        let Some(show_dir) = scrape::derive_show_dir(target_root, target) else {
            return;
        };
        let tvshow_path = nfo::tvshow_nfo_path(&show_dir);
        let bytes = match nfo::build_tvshow_nfo_xml(meta, media) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!("tvshow.nfo build failed: {error}");
                return;
            }
        };
        let root = target_root.to_path_buf();
        let result = self
            .run_blocking(
                move || match scrape::check_output_target(&root, &tvshow_path) {
                    Ok(true) => Ok(()),
                    Ok(false) => scrape::write_file_sync(&root, &tvshow_path, &bytes),
                    Err(error) => Err(error),
                },
            )
            .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("tvshow.nfo rejected or write failed: {error}"),
            Err(error) => tracing::warn!("tvshow.nfo write task failed: {error}"),
        }
    }

    async fn download_artwork(
        &self,
        target: &Path,
        target_root: &Path,
        media: Option<&MediaInfo>,
        is_tv: bool,
    ) -> bool {
        let Some(media) = media else {
            return false;
        };
        let directory = if is_tv {
            let Some(show_dir) = scrape::derive_show_dir(target_root, target) else {
                return false;
            };
            show_dir
        } else {
            target
                .parent()
                .filter(|parent| parent.starts_with(target_root))
                .unwrap_or(target_root)
                .to_path_buf()
        };
        let (poster_dest, fanart_dest) = nfo::artwork_paths(&directory);
        let mut written = false;
        for (raw, destination) in [
            (media.poster_path.as_deref(), poster_dest),
            (media.backdrop_path.as_deref(), fanart_dest),
        ] {
            if destination == target {
                tracing::warn!("refusing to overwrite the transferred media file with artwork");
                continue;
            }
            if is_tv {
                let root = target_root.to_path_buf();
                let dest = destination.clone();
                match self
                    .run_blocking(move || scrape::check_output_target(&root, &dest))
                    .await
                {
                    Ok(Ok(true)) => continue,
                    Ok(Ok(false)) => {}
                    Ok(Err(error)) => {
                        tracing::warn!("artwork target rejected: {error}");
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!("artwork target check failed: {error}");
                        continue;
                    }
                }
            }
            let Some(url) =
                raw.and_then(|raw| nfo::artwork_url_with_policy(raw, self.artwork_allow_private))
            else {
                continue;
            };
            let Some(addrs) = nfo::artwork_resolved_addrs(&url, self.artwork_allow_private).await
            else {
                tracing::warn!("artwork url rejected by public-host policy");
                continue;
            };
            let host = match url.host() {
                Some(url::Host::Domain(domain)) => Some(domain.to_owned()),
                _ => None,
            };
            match self
                .http
                .get_bytes_pinned(
                    ProviderKind::Tmdb,
                    &url,
                    host.as_deref(),
                    &addrs,
                    &[],
                    ARTWORK_TIMEOUT,
                    &[],
                )
                .await
            {
                Ok(bytes) if !bytes.is_empty() && bytes.len() <= ARTWORK_MAX_BYTES => {
                    if scrape::validate_image(&bytes).is_none() {
                        tracing::warn!("artwork content is not a valid JPEG/PNG/WebP image");
                        continue;
                    }
                    let root = target_root.to_path_buf();
                    let result = self
                        .run_blocking(move || scrape::write_file_sync(&root, &destination, &bytes))
                        .await;
                    if matches!(result, Ok(Ok(()))) {
                        written = true;
                    } else if let Ok(Err(error)) = result {
                        tracing::warn!("artwork write failed: {error}");
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!("artwork download failed: {error}");
                }
            }
        }
        written
    }

    async fn refresh_media_servers(&self) {
        let servers = match self.media_servers.list_active_limited(64).await {
            Ok(servers) => servers,
            Err(error) => {
                tracing::warn!("media server list failed: {error}");
                return;
            }
        };
        let futures = servers.into_iter().map(|server| {
            let http = self.http.clone();
            async move {
                match MediaServerClient::from_record(http, &server) {
                    Ok(client) => {
                        if let Err(error) = client.refresh_library().await {
                            tracing::warn!(
                                server_id = server.id,
                                "media server refresh failed: {error}"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            server_id = server.id,
                            "media server client invalid: {error}"
                        );
                    }
                }
            }
        });
        join_all(futures).await;
    }

    async fn run_blocking<T, F>(&self, work: F) -> Result<T, TransferError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let permit = Arc::clone(&self.concurrency)
            .acquire_owned()
            .await
            .map_err(|_| TransferError::Internal("transfer limiter is closed".to_owned()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|error| TransferError::Internal(format!("blocking task failed: {error}")))
    }
}

/// RAII 并发重入守卫。
struct InFlightGuard {
    set: Arc<Mutex<HashSet<i64>>>,
    id: i64,
}

impl InFlightGuard {
    fn try_enter(
        set: Arc<Mutex<HashSet<i64>>>,
        id: i64,
        capacity: usize,
    ) -> Result<Self, TransferError> {
        let mut guard = set.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.contains(&id) {
            return Err(TransferError::Conflict(
                "an operation for this record is already in progress".to_owned(),
            ));
        }
        if guard.len() >= capacity {
            return Err(TransferError::Conflict(
                "too many operations are in progress".to_owned(),
            ));
        }
        guard.insert(id);
        drop(guard);
        Ok(Self { set, id })
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(PoisonError::into_inner);
        guard.remove(&self.id);
    }
}

/// 解析后的源/目标根与源文件信息。
#[derive(Debug, Clone)]
struct ResolvedSource {
    canonical_source: PathBuf,
    target_root: PathBuf,
    relative_source: PathBuf,
    file_name: String,
    file_size: i64,
    extension: String,
}

fn resolve_source(
    watch: &WatchDirectoryRecord,
    source_path: &str,
) -> Result<ResolvedSource, TransferError> {
    let source_root = fs::canonicalize(&watch.source_dir).map_err(|error| {
        invalid(
            "source_dir",
            format!("source directory is not accessible: {}", error.kind()),
        )
    })?;
    let target_root = fs::canonicalize(&watch.target_dir).map_err(|error| {
        invalid(
            "target_dir",
            format!("target directory is not accessible: {}", error.kind()),
        )
    })?;
    if !source_root.is_dir() {
        return Err(invalid("source_dir", "source directory is not a directory"));
    }
    if !target_root.is_dir() {
        return Err(invalid("target_dir", "target directory is not a directory"));
    }
    if source_root.starts_with(&target_root) || target_root.starts_with(&source_root) {
        return Err(invalid(
            "target_dir",
            "source_dir and target_dir must not overlap",
        ));
    }
    let trimmed = source_path.trim();
    if trimmed.is_empty() {
        return Err(invalid("source_path", "source path must not be empty"));
    }
    if trimmed.len() > 4_096 || trimmed.chars().any(char::is_control) {
        return Err(invalid(
            "source_path",
            "source path is too long or contains control characters",
        ));
    }
    let raw = Path::new(trimmed);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        source_root.join(raw)
    };
    let canonical_source = fs::canonicalize(&candidate).map_err(|error| {
        invalid(
            "source_path",
            format!("source file is not accessible: {}", error.kind()),
        )
    })?;
    if canonical_source == source_root || !canonical_source.starts_with(&source_root) {
        return Err(invalid(
            "source_path",
            "source path escapes the configured source directory",
        ));
    }
    let metadata = fs::metadata(&canonical_source).map_err(|error| {
        invalid(
            "source_path",
            format!("source metadata is not accessible: {}", error.kind()),
        )
    })?;
    if !metadata.is_file() {
        return Err(invalid("source_path", "source path is not a regular file"));
    }
    let file_name = canonical_source
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| invalid("source_path", "source file name is not valid UTF-8"))?;
    if is_temporary_name(&file_name) {
        return Err(invalid(
            "source_path",
            "temporary/incomplete files are not eligible for transfer",
        ));
    }
    let extension = canonical_source
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !MEDIA_EXTENSIONS.contains(&extension.as_str()) {
        return Err(invalid(
            "source_path",
            "source file extension is not in the media whitelist",
        ));
    }
    let relative_source = canonical_source
        .strip_prefix(&source_root)
        .map_err(|_| {
            invalid(
                "source_path",
                "source path escapes the configured source directory",
            )
        })?
        .to_path_buf();
    let file_size = i64::try_from(metadata.len())
        .map_err(|_| invalid("source_path", "source file is too large"))?;
    Ok(ResolvedSource {
        canonical_source,
        target_root,
        relative_source,
        file_name,
        file_size,
        extension,
    })
}

fn resolve_title(meta: &MetaInfo, media: Option<&MediaInfo>) -> String {
    if let Some(info) = media {
        let title = info.title.trim();
        if !title.is_empty() {
            return title.to_owned();
        }
    }
    for candidate in [
        meta.name.as_str(),
        meta.cn_name.as_str(),
        meta.en_name.as_str(),
        meta.title.as_str(),
    ] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "Unknown".to_owned()
}

fn resolve_year(meta: &MetaInfo, media: Option<&MediaInfo>) -> Option<i64> {
    let raw = media
        .and_then(|info| info.year.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| meta.year.trim());
    if raw.is_empty() {
        None
    } else {
        raw.parse::<i64>().ok()
    }
}

fn resolve_media_type(watch: &WatchDirectoryRecord, meta: &MetaInfo) -> Option<MediaType> {
    watch.media_type.or(match meta.media_type {
        MediaType::Unknown => None,
        other => Some(other),
    })
}

fn resolve_media_ids(
    meta: &MetaInfo,
    media: Option<&MediaInfo>,
) -> (Option<String>, Option<String>) {
    if let Some(info) = media {
        if let Some(id) = info.tmdb_id {
            return (Some("tmdb".to_owned()), Some(id.to_string()));
        }
        if let Some(id) = info
            .douban_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return (Some("douban".to_owned()), Some(id.to_owned()));
        }
        let source = info.source.trim();
        if let Some(id) = meta
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if !source.is_empty() {
                return (Some(source.to_owned()), Some(id.to_owned()));
            }
        }
    }
    let source = meta
        .media_source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let id = meta
        .media_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (source, id) {
        (Some(source), Some(id)) => (Some(source.to_owned()), Some(id.to_owned())),
        _ => (None, None),
    }
}

struct TemplateVars<'a> {
    title: &'a str,
    year: Option<i64>,
    season: Option<i64>,
    episode: Option<i64>,
    ext: &'a str,
}

fn render_template(template: &str, vars: &TemplateVars<'_>) -> Result<String, TransferError> {
    let mut segments: Vec<String> = Vec::new();
    for segment in template.split('/') {
        let rendered = render_segment(segment, vars)?;
        validate_path_segment(&rendered, "rename_template")?;
        segments.push(rendered);
    }
    if segments.is_empty() || segments.len() > MAX_TEMPLATE_SEGMENTS {
        return Err(invalid_template(
            "template has too many or too few segments",
        ));
    }
    Ok(segments.join("/"))
}

fn invalid_template(message: &str) -> TransferError {
    invalid("rename_template", message)
}

fn render_segment(segment: &str, vars: &TemplateVars<'_>) -> Result<String, TransferError> {
    let mut output = String::with_capacity(segment.len());
    let mut rest = segment;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(invalid_template("unterminated placeholder"));
        };
        let token = &after[..close];
        let (name, format) = match token.split_once(':') {
            Some((name, format)) => (name, Some(format)),
            None => (token, None),
        };
        let value = match name {
            "title" => sanitize_component(vars.title),
            "year" => vars
                .year
                .map(|value| value.to_string())
                .ok_or_else(|| invalid_template("template variable {year} is unavailable"))?,
            "season" => vars
                .season
                .map(|value| value.to_string())
                .ok_or_else(|| invalid_template("template variable {season} is unavailable"))?,
            "episode" => vars
                .episode
                .map(|value| value.to_string())
                .ok_or_else(|| invalid_template("template variable {episode} is unavailable"))?,
            "ext" => vars.ext.to_owned(),
            _ => return Err(invalid_template("unknown template placeholder")),
        };
        let value = match format {
            None => value,
            Some(spec) => {
                if !matches!(name, "year" | "season" | "episode") {
                    return Err(invalid_template(
                        "this placeholder does not support a format specifier",
                    ));
                }
                let width = spec
                    .strip_prefix('0')
                    .and_then(|width| width.parse::<usize>().ok())
                    .filter(|width| (1..=6).contains(width))
                    .ok_or_else(|| invalid_template("format specifier must look like :02"))?;
                format!("{value:0>width$}")
            }
        };
        output.push_str(&value);
        rest = &after[close + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

/// 把变量值清洗成安全路径段：替换禁止字符为空格、合并空白、去除尾随点/空格、
/// 规避 Windows 保留设备名并限制长度。
fn sanitize_component(raw: &str) -> String {
    sanitize_component_with_budget(raw, MAX_SANITIZED_COMPONENT_BYTES)
}

fn sanitize_component_with_budget(raw: &str, max_bytes: usize) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut last_space = false;
    for ch in raw.chars() {
        let forbidden = matches!(
            ch,
            '/' | '\\' | ':' | '\0' | '<' | '>' | '"' | '|' | '?' | '*'
        ) || ch.is_control();
        if forbidden || ch.is_whitespace() {
            if !last_space {
                output.push(' ');
                last_space = true;
            }
        } else {
            output.push(ch);
            last_space = false;
        }
    }
    let mut cleaned = trim_component(&output);
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = "Unknown".to_owned();
    }
    if is_windows_reserved_name(&cleaned) {
        if cleaned.len() >= max_bytes && max_bytes > 0 {
            let truncated = truncate_utf8_bytes(&cleaned, max_bytes - 1).to_owned();
            cleaned = trim_component(&truncated);
        }
        cleaned.push('_');
    }
    if cleaned.len() > max_bytes {
        let truncated = truncate_utf8_bytes(&cleaned, max_bytes).to_owned();
        cleaned = trim_component(&truncated);
        if cleaned.is_empty() {
            cleaned = "Unknown".to_owned();
        }
        if is_windows_reserved_name(&cleaned) {
            if cleaned.len() >= max_bytes && max_bytes > 0 {
                let truncated = truncate_utf8_bytes(&cleaned, max_bytes - 1).to_owned();
                cleaned = trim_component(&truncated);
            }
            cleaned.push('_');
        }
    }
    cleaned
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn trim_component(value: &str) -> String {
    value.trim().trim_end_matches(['.', ' ']).trim().to_owned()
}

fn is_windows_reserved_name(text: &str) -> bool {
    let stem = text
        .split('.')
        .next()
        .unwrap_or(text)
        .trim()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

fn validate_path_segment(segment: &str, field: &'static str) -> Result<(), TransferError> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.ends_with('.')
        || segment.ends_with(' ')
    {
        return Err(invalid(
            field,
            "path segment is empty or has unsafe dot/space edges",
        ));
    }
    if segment.len() > MAX_SEGMENT_BYTES {
        return Err(invalid(field, "path segment is too long"));
    }
    if segment.chars().any(|ch| {
        matches!(
            ch,
            '/' | '\\' | ':' | '\0' | '<' | '>' | '"' | '|' | '?' | '*'
        ) || ch.is_control()
    }) {
        return Err(invalid(field, "path segment contains forbidden characters"));
    }
    if is_windows_reserved_name(segment) {
        return Err(invalid(
            field,
            "path segment is a reserved Windows device name",
        ));
    }
    Ok(())
}

/// 判断文件名是否为未完成临时文件（`.!qB`、`.part`、`.tmp`、`.omnipilot-tmp-*`）。
#[must_use]
pub fn is_temporary_name(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.ends_with(".!qb")
        || lower.ends_with(".part")
        || lower.ends_with(".tmp")
        || lower.starts_with(".omnipilot-tmp-")
}

/// 判断文件名是否为白名单媒体文件且不是临时文件。
#[must_use]
pub fn is_media_file_name(file_name: &str) -> bool {
    if is_temporary_name(file_name) {
        return false;
    }
    Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ext| MEDIA_EXTENSIONS.contains(&ext.as_str()))
}

enum FileOutcome {
    Completed,
    Skipped,
}

struct FileOp {
    source: PathBuf,
    target: PathBuf,
    target_root: PathBuf,
    parent_rel: PathBuf,
    mode: TransferMode,
    overwrite: OverwriteMode,
    source_size: i64,
}

fn io_error(action: &str, error: &io::Error) -> String {
    format!("{action} failed: {}", error.kind())
}

fn perform_transfer(op: &FileOp) -> Result<FileOutcome, String> {
    let target_extension = op
        .target
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !MEDIA_EXTENSIONS.contains(&target_extension.as_str()) {
        return Err("target file extension is not in the media whitelist".to_owned());
    }
    ensure_safe_parent(&op.target_root, &op.parent_rel)?;
    let target_meta = match fs::symlink_metadata(&op.target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error("target metadata", &error)),
    };
    if let Some(metadata) = &target_meta {
        if metadata.is_dir() {
            return Err("target exists and is a directory".to_owned());
        }
        match op.overwrite {
            OverwriteMode::Skip => return Ok(FileOutcome::Skipped),
            OverwriteMode::OverwriteLarger => {
                let target_size = metadata.len();
                let source_size = u64::try_from(op.source_size).unwrap_or(0);
                if source_size <= target_size {
                    return Ok(FileOutcome::Skipped);
                }
            }
            OverwriteMode::Overwrite => {}
        }
    }
    match op.mode {
        TransferMode::Hardlink => {
            let tmp = temp_path(op.target_parent()?);
            let _guard = TempFileGuard::new(tmp.clone());
            match fs::hard_link(&op.source, &tmp) {
                Ok(()) => rename_replace(&tmp, &op.target)
                    .map_err(|error| io_error("target rename", &error))?,
                Err(error) if is_cross_device(&error) => {
                    copy_to_temp(&op.source, &tmp, op.source_size)?;
                    rename_replace(&tmp, &op.target)
                        .map_err(|error| io_error("target rename", &error))?;
                }
                Err(error) => return Err(io_error("hardlink", &error)),
            }
        }
        TransferMode::Symlink => {
            let tmp = temp_path(op.target_parent()?);
            let _guard = TempFileGuard::new(tmp.clone());
            create_symlink(&op.source, &tmp).map_err(|error| io_error("symlink", &error))?;
            rename_replace(&tmp, &op.target).map_err(|error| io_error("target rename", &error))?;
        }
        TransferMode::Copy => {
            let tmp = temp_path(op.target_parent()?);
            let _guard = TempFileGuard::new(tmp.clone());
            copy_to_temp(&op.source, &tmp, op.source_size)?;
            rename_replace(&tmp, &op.target).map_err(|error| io_error("target rename", &error))?;
        }
        TransferMode::Move => match rename_replace(&op.source, &op.target) {
            Ok(()) => {}
            Err(error) if is_cross_device(&error) => {
                let tmp = temp_path(op.target_parent()?);
                let _guard = TempFileGuard::new(tmp.clone());
                copy_to_temp(&op.source, &tmp, op.source_size)?;
                rename_replace(&tmp, &op.target)
                    .map_err(|error| io_error("target rename", &error))?;
                fs::remove_file(&op.source).map_err(|error| io_error("source cleanup", &error))?;
            }
            Err(error) => return Err(io_error("move", &error)),
        },
    }
    Ok(FileOutcome::Completed)
}

impl FileOp {
    fn target_parent(&self) -> Result<&Path, String> {
        self.target
            .parent()
            .ok_or_else(|| "target path has no parent directory".to_owned())
    }
}

fn is_cross_device(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(18) {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(17) {
        return true;
    }
    false
}

fn ensure_safe_parent(root: &Path, relative_parent: &Path) -> Result<(), String> {
    let mut current = root.to_path_buf();
    for component in relative_parent.components() {
        let Component::Normal(name) = component else {
            return Err("target parent contains an unsafe path component".to_owned());
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err("target parent must not contain symbolic links".to_owned());
                }
                if !metadata.is_dir() {
                    return Err("target parent is not a directory".to_owned());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(create_error) => {
                        return Err(io_error("target directory creation", &create_error));
                    }
                }
            }
            Err(error) => return Err(io_error("target parent metadata", &error)),
        }
        let canonical = fs::canonicalize(&current)
            .map_err(|error| io_error("target parent canonicalize", &error))?;
        if !canonical.starts_with(root) {
            return Err("target parent escapes the configured target directory".to_owned());
        }
    }
    Ok(())
}

fn verify_existing_parent(root: &Path, relative_parent: &Path) -> Result<(), String> {
    let mut current = root.to_path_buf();
    for component in relative_parent.components() {
        let Component::Normal(name) = component else {
            return Err("parent contains an unsafe path component".to_owned());
        };
        current.push(name);
        let metadata = fs::symlink_metadata(&current)
            .map_err(|error| format!("parent directory is not accessible: {}", error.kind()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("parent must be a real directory without symbolic links".to_owned());
        }
        let canonical =
            fs::canonicalize(&current).map_err(|error| io_error("parent canonicalize", &error))?;
        if !canonical.starts_with(root) {
            return Err("parent escapes the configured directory".to_owned());
        }
    }
    Ok(())
}

fn rename_replace(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error)
            if cfg!(windows)
                && matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
        {
            let metadata = fs::symlink_metadata(to)?;
            if metadata.is_dir() {
                return Err(error);
            }
            fs::remove_file(to)?;
            fs::rename(from, to)
        }
        Err(error) => Err(error),
    }
}

fn copy_to_temp(source: &Path, tmp: &Path, expected_size: i64) -> Result<(), String> {
    let copied = fs::copy(source, tmp).map_err(|error| io_error("copy", &error))?;
    let expected = u64::try_from(expected_size).unwrap_or(u64::MAX);
    if copied != expected {
        return Err("copied byte count does not match source size".to_owned());
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .open(tmp)
        .map_err(|error| io_error("temp file open", &error))?;
    file.sync_all()
        .map_err(|error| io_error("temp file sync", &error))?;
    Ok(())
}

fn create_symlink(source: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(source, link)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (source, link);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symbolic links are not supported on this platform",
        ))
    }
}

fn temp_path(directory: &Path) -> PathBuf {
    let mut bytes = [0_u8; 12];
    if getrandom::fill(&mut bytes).is_err() {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let seed = (counter as u128) ^ (nanos << 20) ^ u128::from(std::process::id());
        bytes.copy_from_slice(&seed.to_le_bytes()[..12]);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(28);
    name.push_str(".omnipilot-tmp-");
    for byte in bytes {
        name.push(HEX[usize::from(byte >> 4)] as char);
        name.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    directory.join(name)
}

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::debug!("temp file cleanup failed: {}", error.kind());
            }
        }
    }
}

enum RollbackFailure {
    Conflict(String),
    Io(String),
}

fn relative_within(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return None;
        }
    }
    Some(relative.to_path_buf())
}

fn rollback_files(
    record: &TransferRecord,
    watch: &WatchDirectoryRecord,
) -> Result<(), RollbackFailure> {
    let source_root = fs::canonicalize(&watch.source_dir)
        .map_err(|error| RollbackFailure::Io(io_error("source directory canonicalize", &error)))?;
    let target_root = fs::canonicalize(&watch.target_dir)
        .map_err(|error| RollbackFailure::Io(io_error("target directory canonicalize", &error)))?;
    let target = PathBuf::from(&record.target_path);
    let target_rel = relative_within(&target_root, &target).ok_or_else(|| {
        RollbackFailure::Conflict(
            "target path is outside the configured target directory".to_owned(),
        )
    })?;
    let target_parent_rel = target_rel
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    verify_existing_parent(&target_root, &target_parent_rel).map_err(RollbackFailure::Conflict)?;
    let target_meta = fs::symlink_metadata(&target).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            RollbackFailure::Conflict("target file no longer exists".to_owned())
        } else {
            RollbackFailure::Io(io_error("target metadata", &error))
        }
    })?;
    if target_meta.is_dir() {
        return Err(RollbackFailure::Conflict(
            "target path is a directory".to_owned(),
        ));
    }
    match record.transfer_mode {
        TransferMode::Move => {
            let source = PathBuf::from(&record.source_path);
            let source_rel = relative_within(&source_root, &source).ok_or_else(|| {
                RollbackFailure::Conflict(
                    "source path is outside the configured source directory".to_owned(),
                )
            })?;
            let source_parent_rel = source_rel
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            verify_existing_parent(&source_root, &source_parent_rel)
                .map_err(RollbackFailure::Conflict)?;
            if fs::symlink_metadata(&source).is_ok() {
                return Err(RollbackFailure::Conflict(
                    "source path already exists; refusing to overwrite during rollback".to_owned(),
                ));
            }
            match fs::rename(&target, &source) {
                Ok(()) => {}
                Err(error) if is_cross_device(&error) => {
                    let parent = source.parent().ok_or_else(|| {
                        RollbackFailure::Io("source path has no parent".to_owned())
                    })?;
                    let tmp = temp_path(parent);
                    let _guard = TempFileGuard::new(tmp.clone());
                    let size = i64::try_from(target_meta.len())
                        .map_err(|_| RollbackFailure::Io("target file is too large".to_owned()))?;
                    copy_to_temp(&target, &tmp, size).map_err(RollbackFailure::Io)?;
                    rename_replace(&tmp, &source)
                        .map_err(|error| RollbackFailure::Io(io_error("source rename", &error)))?;
                    fs::remove_file(&target)
                        .map_err(|error| RollbackFailure::Io(io_error("target cleanup", &error)))?;
                }
                Err(error) => {
                    return Err(RollbackFailure::Io(io_error("rollback move", &error)));
                }
            }
        }
        TransferMode::Hardlink | TransferMode::Symlink | TransferMode::Copy => {
            fs::remove_file(&target)
                .map_err(|error| RollbackFailure::Io(io_error("target removal", &error)))?;
        }
    }
    Ok(())
}
