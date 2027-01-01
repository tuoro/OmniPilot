//! 独立原地影视刮削服务。
//!
//! 与「整理转移 / Watcher」解耦：不移动、不重命名任何视频文件，只在已配置且
//! 启用的媒体库根目录（电影 / 剧集）或监控目录目标目录内生成 NFO、海报与背景图。
//! 所有路径都经过词法校验、根目录 containment 与逐段符号链接校验；Unix 下写文件
//! 以允许根目录 fd 为锚点逐段 `openat(O_NOFOLLOW)` 到父目录，在同目录临时文件
//! 完成 `sync_all` 后经 `statat(SYMLINK_NOFOLLOW)` 校验再 `renameat` 原子替换，
//! 非 Unix 平台采用同目录 `create_new` 临时文件 + `sync_all` + 原子 `rename`
//! 回退路径，绝不跟随符号链接覆盖根目录之外的文件。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use omni_clients::{HttpClient, MediaInfo, MediaScraper, ProviderKind};
use omni_core::MediaType;
use omni_meta::{CustomWordRules, MetaInfo, recognize_path};
use omni_storage::{
    DownloaderRepo, LibraryIdentityUpdate, LibraryItem, LibraryItemType, LibraryRepo, LibraryRoot,
    LibraryRootKind, NewLibraryItem, StorageError, WatchDirectoryRepo, virtual_series_path,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::nfo;

/// 默认单次刮削处理的视频文件上限。
pub const DEFAULT_SCRAPE_LIMIT: usize = 200;
/// 单次刮削处理的视频文件硬上限。
pub const MAX_SCRAPE_LIMIT: usize = 500;
/// 目录遍历最大深度。
pub const MAX_SCRAPE_DEPTH: usize = 16;
/// 单次刮削任务内并行处理的单元数。
pub const MAX_SCRAPE_CONCURRENCY: usize = 4;
/// 同时运行的刮削任务上限（HTTP 与 MCP 共享同一门闩）。
pub const MAX_SCRAPE_TASKS: usize = 2;
/// 单次遍历扫描的文件硬上限（防止超大目录 DoS）。
pub const MAX_SCRAPE_SCAN_FILES: usize = 10_000;
/// 单张海报 / 背景图响应体上限（16 MiB）。
pub const MAX_ARTWORK_BYTES: usize = 16 * 1024 * 1024;

const ARTWORK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PATH_BYTES: usize = 4096;
const MAX_ERROR_CHARS: usize = 240;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 原地刮削错误。
#[derive(Debug, thiserror::Error)]
pub enum ScrapeError {
    /// 输入参数校验失败（HTTP 422）。
    #[error("invalid {field}: {message}")]
    InvalidInput {
        /// 出错的字段名。
        field: &'static str,
        /// 面向用户的中文说明。
        message: String,
    },
    /// 安全边界拒绝（HTTP 403）。
    #[error("{0}")]
    Forbidden(String),
    /// 目标不存在（HTTP 404）。
    #[error("{0}")]
    NotFound(String),
    /// 并发刮削任务已达上限（HTTP 429）。
    #[error("刮削任务正忙（最多 2 个并发任务），请稍后再试")]
    Busy,
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// Emby 增量扫描错误。
    #[error("emby error: {0}")]
    Emby(#[from] omni_emby::EmbyError),
    /// 内部错误。
    #[error("internal error: {0}")]
    Internal(String),
}

/// 刮削结果存储模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrapeStorageMode {
    /// 托管模式（默认）：元数据写入 SQLite，封面写入 `{data_dir}/media/artwork/`，
    /// 绝不向源/做种目录写入任何文件。
    #[default]
    Managed,
    /// 旁挂模式：兼容 PR #24，原地写入 `.nfo` / `tvshow.nfo` / `poster.jpg` / `fanart.jpg`。
    Sidecar,
}

/// 原地刮削选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrapeOptions {
    /// 显式媒体类型（仅 `movie` / `tv`）；缺省时按根目录类型或路径识别推导。
    pub media_type: Option<MediaType>,
    /// 手动指定 TMDB ID 纠偏；必须大于 0，且仅允许单影片 / 单剧集范围。
    pub tmdb_id: Option<i64>,
    /// 是否覆盖已存在的 NFO。
    pub overwrite_nfo: bool,
    /// 是否覆盖已存在的海报 / 背景图。
    pub overwrite_artwork: bool,
    /// 是否下载海报 / 背景图。
    pub download_artwork: bool,
    /// 是否仅预览而不写盘。
    pub dry_run: bool,
    /// 单次最多处理的待刮削工作条目数（1..=500）；非 `dry_run` 下已完全具备
    /// NFO / 图片而直接跳过的条目计入 `total_scanned` 与 `skipped`，但不消耗该配额。
    pub limit: usize,
    /// 刮削结果存储模式（默认 `managed`，零污染源目录）。
    pub storage_mode: ScrapeStorageMode,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            media_type: None,
            tmdb_id: None,
            overwrite_nfo: false,
            overwrite_artwork: false,
            download_artwork: true,
            dry_run: false,
            limit: DEFAULT_SCRAPE_LIMIT,
            storage_mode: ScrapeStorageMode::Managed,
        }
    }
}

/// 手动识别纠偏请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentifyRequest {
    /// 媒体类型（`Movie` / `Tv`）。
    pub media_type: MediaType,
    /// TMDB ID（必须大于 0）。
    pub tmdb_id: i64,
    /// 季号（剧集，可选；缺省沿用条目现有季号或 0）。
    pub season_number: Option<i64>,
    /// 集号（剧集，可选；缺省沿用条目现有集号或 0）。
    pub episode_number: Option<i64>,
    /// 是否下载并写入托管封面（默认 true）。
    pub download_artwork: bool,
    /// 是否锁定元数据（默认 true）。
    pub lock: bool,
}

/// 单个视频文件的刮削结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrapeItemReport {
    /// 相对允许根目录的展示路径（使用 `/` 分隔）。
    pub relative_path: String,
    /// 状态：`scraped` / `skipped` / `failed` / `preview`。
    pub status: String,
    /// 媒体类型。
    pub media_type: MediaType,
    /// 标题（刮削结果优先，否则本地识别）。
    pub title: Option<String>,
    /// 年份。
    pub year: Option<String>,
    /// TMDB ID。
    pub tmdb_id: Option<i64>,
    /// 季号（仅剧集）。
    pub season: Option<i64>,
    /// 集号（仅剧集）。
    pub episode: Option<i64>,
    /// 是否写入了本集 / 本影片的 NFO。
    pub nfo_written: bool,
    /// 是否写入了所属剧集的 `tvshow.nfo`。
    pub tvshow_nfo_written: bool,
    /// 是否写入了海报。
    pub poster_written: bool,
    /// 是否写入了背景图。
    pub fanart_written: bool,
    /// 是否将元数据写入 SQLite `library_items`（仅 `managed` 模式）。
    #[serde(default)]
    pub metadata_written: bool,
    /// 脱敏后的可读错误摘要。
    pub error: Option<String>,
}

/// 一次原地刮削任务的汇总结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrapeReport {
    /// 是否预览模式（零写盘）。
    pub dry_run: bool,
    /// 命中的媒体库根目录 ID；仅命中监控目录目标目录时为 `None`。
    pub root_id: Option<i64>,
    /// 相对根目录路径或规范展示名（绝不返回宿主机绝对路径）。
    pub target_path: String,
    /// 本次扫描并纳入报告的条目总数（含直接跳过的完整条目）。
    pub total_scanned: usize,
    /// 状态为 `scraped` 的条目数。
    pub scraped: usize,
    /// 状态为 `skipped` 的条目数。
    pub skipped: usize,
    /// 状态为 `failed` 的条目数。
    pub failed: usize,
    /// 实际写入的 NFO 数量（含 `tvshow.nfo`）。
    pub nfo_written_count: usize,
    /// 本次实际写入的唯一目标图片文件数（海报 + 背景图，按目标路径去重）。
    pub artwork_written_count: usize,
    /// 是否触发了 Emby 增量扫描。
    pub rescanned: bool,
    /// 是否因待刮项超过 `limit` 或触达遍历文件硬上限而截断。
    pub truncated: bool,
    /// 条目结果列表。
    pub items: Vec<ScrapeItemReport>,
}

/// 独立原地影视刮削服务（由 API / MCP 共享）。
#[derive(Clone)]
pub struct ScrapeService {
    library: LibraryRepo,
    watch_directories: WatchDirectoryRepo,
    scraper: MediaScraper,
    http: HttpClient,
    artwork_allow_private: Arc<AtomicBool>,
    task_permits: Arc<Semaphore>,
    managed_media_dir: Option<PathBuf>,
    downloaders: Option<DownloaderRepo>,
}

impl fmt::Debug for ScrapeService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ScrapeService")
            .field(
                "artwork_allow_private",
                &self.artwork_allow_private.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl ScrapeService {
    /// 构造刮削服务。生产默认禁止私网 / 回环封面地址。
    #[must_use]
    pub fn new(
        library: LibraryRepo,
        watch_directories: WatchDirectoryRepo,
        scraper: MediaScraper,
        http: HttpClient,
    ) -> Self {
        let env_allow = std::env::var("OMNIPILOT_ALLOW_PRIVATE_ARTWORK")
            .or_else(|_| std::env::var("OMNIPILOT_ALLOW_PRIVATE_SCRAPE_ARTWORK"))
            .or_else(|_| std::env::var("OMNIPILOT_SCRAPE_ALLOW_PRIVATE_ARTWORK"))
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes"));
        Self {
            library,
            watch_directories,
            scraper,
            http,
            artwork_allow_private: Arc::new(AtomicBool::new(env_allow)),
            task_permits: Arc::new(Semaphore::new(MAX_SCRAPE_TASKS)),
            managed_media_dir: None,
            downloaders: None,
        }
    }

    /// 注入下载器仓储，使后台重扫同样实时联动未完成种子并回填/清理绑定。
    #[must_use]
    pub fn with_downloaders(mut self, downloaders: DownloaderRepo) -> Self {
        self.downloaders = Some(downloaders);
        self
    }

    /// 注入托管媒体数据根目录（`{data_dir}/media`）；`managed` 模式必需。
    #[must_use]
    pub fn with_managed_media_dir(mut self, managed_media_dir: PathBuf) -> Self {
        self.managed_media_dir = Some(managed_media_dir);
        self
    }

    /// 仅测试夹具：允许回环 / 私网字面量主机作为封面地址。
    #[doc(hidden)]
    #[must_use]
    pub fn with_private_artwork_for_tests(self) -> Self {
        self.artwork_allow_private.store(true, Ordering::SeqCst);
        self
    }

    /// 仅测试夹具：在共享服务实例上动态开关私网封面地址放行。
    #[doc(hidden)]
    pub fn set_allow_private_artwork_for_tests(&self, allow: bool) {
        self.artwork_allow_private.store(allow, Ordering::SeqCst);
    }

    fn acquire_task_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, ScrapeError> {
        self.task_permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| ScrapeError::Busy)
    }

    /// 原地刮削指定路径（必须在已配置且启用的影视媒体库根目录或监控目标目录内）。
    ///
    /// # Errors
    ///
    /// - [`ScrapeError::InvalidInput`]：路径不合法、选项非法或 `tmdb_id` 作用范围不唯一；
    /// - [`ScrapeError::Forbidden`]：越出允许根目录或路径链包含符号链接；
    /// - [`ScrapeError::NotFound`]：目标路径不存在；
    /// - [`ScrapeError::Busy`]：同时运行的刮削任务已达上限；
    /// - [`ScrapeError::Storage`]：读取根目录配置失败。
    pub async fn scrape_path(
        &self,
        path: &str,
        options: ScrapeOptions,
    ) -> Result<ScrapeReport, ScrapeError> {
        let _permit = self.acquire_task_permit()?;
        let options = validate_options(options)?;
        let resolved = self.resolve_target(path).await?;
        self.scrape_resolved(resolved, options).await
    }

    /// 按媒体库根目录 ID 原地刮削，并在满足条件时触发 Emby 增量扫描。
    ///
    /// `rescan_after` 仅在非 `dry_run` 且实际写入至少 1 份 NFO 或图片时生效。
    ///
    /// # Errors
    ///
    /// 除 [`ScrapeError::InvalidInput`] / [`ScrapeError::Forbidden`] /
    /// [`ScrapeError::Storage`] 外，根目录不存在返回 [`ScrapeError::NotFound`]，
    /// 音乐 / 有声书库返回 [`ScrapeError::InvalidInput`]，并发饱和返回
    /// [`ScrapeError::Busy`]，扫描失败返回 [`ScrapeError::Emby`]。
    pub async fn scrape_library_root(
        &self,
        root_id: i64,
        options: ScrapeOptions,
        rescan_after: bool,
    ) -> Result<ScrapeReport, ScrapeError> {
        let _permit = self.acquire_task_permit()?;
        let options = validate_options(options)?;
        let root = self
            .library
            .get_root(root_id)
            .await?
            .ok_or_else(|| ScrapeError::NotFound("媒体库根目录不存在".to_owned()))?;
        validate_root_kind(&root)?;
        if !root.enabled {
            return Err(ScrapeError::InvalidInput {
                field: "enabled",
                message: "媒体库未启用，无法执行原地刮削".to_owned(),
            });
        }
        let canonical = safe_root_dir(Path::new(&root.path)).ok_or_else(|| {
            ScrapeError::Forbidden(
                "媒体库根目录不存在、不是目录或为符号链接，已拒绝刮削".to_owned(),
            )
        })?;
        let allowed = AllowedRoot {
            path: canonical.clone(),
            display_name: display_name_or(&root.name, "媒体库"),
            root_id: Some(root.id),
            root_kind: Some(root.kind),
            media_type: None,
        };
        let resolved = ResolvedTarget {
            root: allowed,
            target: canonical,
            target_path: display_name_or(&root.name, "媒体库"),
        };
        let mut report = self.scrape_resolved(resolved, options).await?;
        if rescan_after
            && !report.dry_run
            && (report.nfo_written_count > 0
                || report.artwork_written_count > 0
                || report.items.iter().any(|item| item.metadata_written))
        {
            if let Some(downloaders) = &self.downloaders {
                crate::library_safety::scan_library_root_with_downloaders(
                    &self.http,
                    downloaders,
                    &self.library,
                    &root,
                    self.managed_media_dir.as_deref(),
                )
                .await?;
            } else {
                omni_emby::scan_library_root_with_downloader_state(
                    &self.library,
                    &root,
                    self.managed_media_dir.as_deref(),
                    &omni_emby::DownloaderScanState::default(),
                )
                .await?;
            }
            report.rescanned = true;
        }
        Ok(report)
    }

    async fn scrape_resolved(
        &self,
        resolved: ResolvedTarget,
        options: ScrapeOptions,
    ) -> Result<ScrapeReport, ScrapeError> {
        let target = resolved.target.clone();
        let root_path = resolved.root.path.clone();
        let (paths, scan_truncated) =
            tokio::task::spawn_blocking(move || collect_video_candidates(&target, &root_path))
                .await
                .map_err(|error| ScrapeError::Internal(format!("扫描任务失败: {error}")))??;

        if options.tmdb_id.is_some() && scan_truncated {
            return Err(ScrapeError::InvalidInput {
                field: "tmdb_id",
                message: format!(
                    "指定 tmdb_id 时需要遍历完整目标目录，但目录超过 {MAX_SCRAPE_SCAN_FILES} 个文件的安全上限"
                ),
            });
        }

        let mut candidates = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(candidate) = build_candidate(&path, &resolved, &options)? {
                candidates.push(candidate);
            }
        }

        if options.tmdb_id.is_some() {
            validate_tmdb_scope(&options, &candidates)?;
        }

        // 混合根 / 托管模式：已有 `metadata_locked = 1` 条目保持原类型（电影/剧集）。
        if options.storage_mode == ScrapeStorageMode::Managed && !options.dry_run {
            if let Some(root_id) = resolved.root.root_id {
                for candidate in &mut candidates {
                    let path = candidate_item_path(&candidate.path);
                    let Some(existing) = self.library.find_item_by_path(root_id, &path).await?
                    else {
                        continue;
                    };
                    if !existing.metadata_locked {
                        continue;
                    }
                    match existing.item_type {
                        LibraryItemType::Movie => {
                            candidate.media_type = MediaType::Movie;
                            candidate.season = None;
                            candidate.episode = None;
                            candidate.show_dir = None;
                            candidate.show_meta = None;
                        }
                        LibraryItemType::Episode => {
                            candidate.media_type = MediaType::Tv;
                            if candidate.season.is_none() {
                                candidate.season = existing.season_number;
                            }
                            if candidate.episode.is_none() {
                                candidate.episode = existing.episode_number;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let mut truncated = scan_truncated;
        let mut selected: Vec<Candidate> = Vec::new();
        let mut skipped_items: Vec<ScrapeItemReport> = Vec::new();
        let mut pending_count = 0_usize;
        for candidate in candidates {
            let complete = if options.dry_run {
                false
            } else if options.storage_mode == ScrapeStorageMode::Managed {
                self.managed_candidate_complete(&resolved.root, &candidate, &options)
                    .await?
            } else {
                candidate_is_complete(&resolved.root, &candidate, &options)
            };
            if complete {
                skipped_items.push(complete_item(&candidate, &options));
                continue;
            }
            if pending_count >= options.limit {
                truncated = true;
                continue;
            }
            pending_count += 1;
            selected.push(candidate);
        }

        if options.tmdb_id.is_some() && !options.dry_run && !selected.is_empty() {
            // 显式 tmdb_id 的手动刮削：只有真正有待写入条目时才清空 L1；L2 里的正确结果仍直接复用。
            self.scraper.invalidate_all();
        }

        let units = build_units(selected);
        let root = &resolved.root;
        let option_ref = &options;
        let coordinator = Arc::new(ArtworkCoordinator::default());
        let batches: Vec<Vec<ScrapeItemReport>> = futures_util::stream::iter(units)
            .map(|unit| {
                let coordinator = Arc::clone(&coordinator);
                async move {
                    self.process_unit(root, unit, option_ref, &coordinator)
                        .await
                }
            })
            .buffer_unordered(MAX_SCRAPE_CONCURRENCY)
            .collect()
            .await;
        let mut items = skipped_items;
        items.extend(batches.into_iter().flatten());
        let artwork_written_count = if options.storage_mode == ScrapeStorageMode::Managed {
            items
                .iter()
                .map(|item| usize::from(item.poster_written) + usize::from(item.fanart_written))
                .sum()
        } else {
            coordinator.written_count()
        };
        Ok(build_report(
            options.dry_run,
            root,
            resolved.target_path,
            truncated,
            items,
            artwork_written_count,
        ))
    }

    async fn process_unit(
        &self,
        root: &AllowedRoot,
        unit: WorkUnit,
        options: &ScrapeOptions,
        coordinator: &ArtworkCoordinator,
    ) -> Vec<ScrapeItemReport> {
        match unit {
            WorkUnit::Movie(candidate) => {
                if options.storage_mode == ScrapeStorageMode::Managed {
                    vec![self.process_movie_managed(root, *candidate, options).await]
                } else {
                    vec![
                        self.process_movie(root, *candidate, options, coordinator)
                            .await,
                    ]
                }
            }
            WorkUnit::Show {
                show_dir,
                show_meta,
                episodes,
            } => {
                if options.storage_mode == ScrapeStorageMode::Managed {
                    self.process_show_managed(root, show_dir, *show_meta, episodes, options)
                        .await
                } else {
                    self.process_show(root, show_dir, *show_meta, episodes, options, coordinator)
                        .await
                }
            }
        }
    }

    async fn fetch_media(
        &self,
        meta: &MetaInfo,
        media_type: MediaType,
        tmdb_id: Option<i64>,
    ) -> (Option<MediaInfo>, Option<String>) {
        if let Some(id) = tmdb_id {
            let type_name = if media_type == MediaType::Tv {
                "tv"
            } else {
                "movie"
            };
            match self
                .scraper
                .detail("tmdb", &id.to_string(), Some(type_name))
                .await
            {
                Ok(mut info) => {
                    if info.tmdb_id.is_none() {
                        info.tmdb_id = u64::try_from(id).ok();
                    }
                    info.media_type = media_type;
                    (Some(info), None)
                }
                Err(error) => (
                    None,
                    Some(format!(
                        "TMDB 元数据获取失败: {}",
                        sanitize_error(&error.to_string())
                    )),
                ),
            }
        } else {
            match self.scraper.recognize_media(meta).await {
                Ok(info) => (info, None),
                Err(error) => {
                    tracing::debug!(
                        "scrape recognize_media degraded to local metadata: {}",
                        sanitize_error(&error.to_string())
                    );
                    (None, None)
                }
            }
        }
    }

    async fn write_artwork(
        &self,
        root: &AllowedRoot,
        plan: Option<(String, PathBuf)>,
        label: &str,
        coordinator: &ArtworkCoordinator,
        errors: &mut Vec<String>,
    ) -> bool {
        let Some((raw, path)) = plan else {
            return false;
        };
        let flight = coordinator.flight(&path);
        let mut state = flight.lock().await;
        if let Some(result) = state.as_ref() {
            if let Err(message) = result {
                errors.push(message.clone());
            }
            return false;
        }
        let result = match self.download_artwork(&raw).await {
            Ok(bytes) => match self.write_file(&root.path, &path, &bytes).await {
                Ok(()) => {
                    coordinator.mark_written(&path);
                    Ok(())
                }
                Err(error) => Err(format!("写入{label}失败: {error}")),
            },
            Err(error) => Err(format!("{label}下载失败: {error}")),
        };
        let written = result.is_ok();
        if let Err(message) = &result {
            errors.push(message.clone());
        }
        *state = Some(result);
        written
    }

    async fn process_movie(
        &self,
        root: &AllowedRoot,
        candidate: Candidate,
        options: &ScrapeOptions,
        coordinator: &ArtworkCoordinator,
    ) -> ScrapeItemReport {
        let mut item = base_item(&candidate, MediaType::Movie, None, None);
        let (media, media_error) = self
            .fetch_media(&candidate.meta, MediaType::Movie, options.tmdb_id)
            .await;
        item.title = Some(report_title(&candidate.meta, media.as_ref()));
        item.year = report_year(&candidate.meta, media.as_ref());
        item.tmdb_id = report_tmdb_id(media.as_ref(), options.tmdb_id);
        if let Some(error) = media_error {
            item.status = "failed".to_owned();
            item.error = Some(error);
            return item;
        }
        let nfo_bytes = match nfo::build_nfo_xml(&candidate.meta, media.as_ref(), None, None) {
            Ok(bytes) => bytes,
            Err(error) => {
                item.status = "failed".to_owned();
                item.error = Some(format!(
                    "生成 NFO 失败: {}",
                    sanitize_error(&error.to_string())
                ));
                return item;
            }
        };
        let nfo_path = nfo::nfo_path_for(&candidate.path);
        let directory = candidate
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.path.clone());
        let (poster_path, fanart_path) = nfo::artwork_paths(&directory);

        let mut errors: Vec<String> = Vec::new();
        let mut write_nfo = false;
        match check_output_target(&root.path, &nfo_path) {
            Ok(exists) => write_nfo = options.overwrite_nfo || !exists,
            Err(error) => errors.push(format!("NFO 目标不安全: {error}")),
        }

        let poster_url = media_artwork_url(media.as_ref(), true);
        let fanart_url = media_artwork_url(media.as_ref(), false);
        let poster_plan =
            plan_artwork(root, options, &poster_path, poster_url, "海报", &mut errors);
        let fanart_plan = plan_artwork(
            root,
            options,
            &fanart_path,
            fanart_url,
            "背景图",
            &mut errors,
        );

        if options.dry_run {
            finish_item(&mut item, &errors, true);
            return item;
        }

        if write_nfo {
            match self.write_file(&root.path, &nfo_path, &nfo_bytes).await {
                Ok(()) => item.nfo_written = true,
                Err(error) => errors.push(format!("写入 NFO 失败: {error}")),
            }
        }
        if self
            .write_artwork(root, poster_plan, "海报", coordinator, &mut errors)
            .await
        {
            item.poster_written = true;
        }
        if self
            .write_artwork(root, fanart_plan, "背景图", coordinator, &mut errors)
            .await
        {
            item.fanart_written = true;
        }
        finish_item(&mut item, &errors, false);
        item
    }

    async fn process_show(
        &self,
        root: &AllowedRoot,
        show_dir: Option<PathBuf>,
        show_meta: MetaInfo,
        episodes: Vec<Candidate>,
        options: &ScrapeOptions,
        coordinator: &ArtworkCoordinator,
    ) -> Vec<ScrapeItemReport> {
        let (media, media_error) = self
            .fetch_media(&show_meta, MediaType::Tv, options.tmdb_id)
            .await;
        let mut items: Vec<ScrapeItemReport> = episodes
            .iter()
            .map(|candidate| {
                let mut item = base_item(
                    candidate,
                    MediaType::Tv,
                    candidate.season,
                    candidate.episode,
                );
                item.title = Some(report_title(&show_meta, media.as_ref()));
                item.year = report_year(&show_meta, media.as_ref());
                item.tmdb_id = report_tmdb_id(media.as_ref(), options.tmdb_id);
                item
            })
            .collect();
        if let Some(error) = media_error {
            for item in &mut items {
                item.status = "failed".to_owned();
                item.error = Some(error.clone());
            }
            return items;
        }

        let mut show_errors: Vec<String> = Vec::new();
        let show_level_dir = show_dir.as_deref().filter(|dir| *dir != root.path);
        if let Some(show_dir) = show_level_dir {
            if let Err(error) = check_directory_target(&root.path, show_dir) {
                show_errors.push(error);
            }
        }
        let show_dir_safe = show_errors.is_empty();
        let tvshow_path = show_level_dir.map(nfo::tvshow_nfo_path);
        let poster_path = show_level_dir.map(|dir| nfo::artwork_paths(dir).0);
        let fanart_path = show_level_dir.map(|dir| nfo::artwork_paths(dir).1);
        let mut write_tvshow = false;
        let mut tvshow_bytes: Option<Vec<u8>> = None;
        let mut poster_plan = None;
        let mut fanart_plan = None;
        if show_dir_safe {
            if let Some(tvshow_path) = tvshow_path.as_deref() {
                match check_output_target(&root.path, tvshow_path) {
                    Ok(exists) => {
                        if options.overwrite_nfo || !exists {
                            match nfo::build_tvshow_nfo_xml(&show_meta, media.as_ref()) {
                                Ok(bytes) => {
                                    write_tvshow = true;
                                    tvshow_bytes = Some(bytes);
                                }
                                Err(error) => show_errors.push(format!(
                                    "生成 tvshow.nfo 失败: {}",
                                    sanitize_error(&error.to_string())
                                )),
                            }
                        }
                    }
                    Err(error) => show_errors.push(format!("tvshow.nfo 目标不安全: {error}")),
                }
            }
            if let Some(poster_path) = poster_path.as_deref() {
                poster_plan = plan_artwork(
                    root,
                    options,
                    poster_path,
                    media_artwork_url(media.as_ref(), true),
                    "海报",
                    &mut show_errors,
                );
            }
            if let Some(fanart_path) = fanart_path.as_deref() {
                fanart_plan = plan_artwork(
                    root,
                    options,
                    fanart_path,
                    media_artwork_url(media.as_ref(), false),
                    "背景图",
                    &mut show_errors,
                );
            }
        }

        let mut tvshow_written = false;
        let mut poster_written = false;
        let mut fanart_written = false;
        if !options.dry_run {
            if write_tvshow {
                if let (Some(tvshow_path), Some(bytes)) =
                    (tvshow_path.as_deref(), tvshow_bytes.as_deref())
                {
                    match self.write_file(&root.path, tvshow_path, bytes).await {
                        Ok(()) => tvshow_written = true,
                        Err(error) => show_errors.push(format!("写入 tvshow.nfo 失败: {error}")),
                    }
                }
            }
            if self
                .write_artwork(root, poster_plan, "海报", coordinator, &mut show_errors)
                .await
            {
                poster_written = true;
            }
            if self
                .write_artwork(root, fanart_plan, "背景图", coordinator, &mut show_errors)
                .await
            {
                fanart_written = true;
            }
        }

        for (index, (candidate, item)) in episodes.iter().zip(items.iter_mut()).enumerate() {
            let mut errors = show_errors.clone();
            let nfo_path = nfo::nfo_path_for(&candidate.path);
            let mut write_episode_nfo = false;
            match check_output_target(&root.path, &nfo_path) {
                Ok(exists) => write_episode_nfo = options.overwrite_nfo || !exists,
                Err(error) => errors.push(format!("NFO 目标不安全: {error}")),
            }
            let episode_bytes = match nfo::build_nfo_xml(
                &show_meta,
                media.as_ref(),
                candidate.season,
                candidate.episode,
            ) {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    errors.push(format!(
                        "生成 NFO 失败: {}",
                        sanitize_error(&error.to_string())
                    ));
                    None
                }
            };
            if !options.dry_run && write_episode_nfo {
                if let Some(bytes) = episode_bytes.as_deref() {
                    match self.write_file(&root.path, &nfo_path, bytes).await {
                        Ok(()) => item.nfo_written = true,
                        Err(error) => errors.push(format!("写入 NFO 失败: {error}")),
                    }
                }
            }
            if index == 0 && !options.dry_run {
                item.tvshow_nfo_written = tvshow_written;
                item.poster_written = poster_written;
                item.fanart_written = fanart_written;
            }
            finish_item(item, &errors, options.dry_run);
        }
        items
    }

    fn managed_dir(&self) -> Result<PathBuf, ScrapeError> {
        self.managed_media_dir
            .clone()
            .ok_or_else(|| ScrapeError::InvalidInput {
                field: "storage_mode",
                message: "未配置托管媒体目录（managed 模式不可用）".to_owned(),
            })
    }

    /// 托管模式条目是否已完整（元数据已锁定 + TMDB ID + 托管封面存在）。
    async fn managed_candidate_complete(
        &self,
        root: &AllowedRoot,
        candidate: &Candidate,
        options: &ScrapeOptions,
    ) -> Result<bool, ScrapeError> {
        let Some(root_id) = root.root_id else {
            return Ok(false);
        };
        let path = candidate_item_path(&candidate.path);
        let Some(existing) = self.library.find_item_by_path(root_id, &path).await? else {
            return Ok(false);
        };
        if options.tmdb_id.is_some() {
            return Ok(false);
        }
        let metadata_ok =
            existing.metadata_locked && existing.tmdb_id.is_some() && !options.overwrite_nfo;
        let artwork_ok = if options.overwrite_artwork {
            false
        } else if let Some(managed) = self.managed_media_dir.as_ref() {
            // 源目录本地封面路径不是托管封面：即使磁盘上已有托管图，也需再处理一次以归一化。
            let paths_managed = |path: &Option<String>| {
                path.as_deref()
                    .is_none_or(|value| omni_emby::is_managed_artwork_path(managed, value))
            };
            let paths_normalized =
                paths_managed(&existing.poster_path) && paths_managed(&existing.backdrop_path);
            if options.download_artwork {
                paths_normalized
                    && omni_emby::artwork_path(managed, existing.id, false).is_file()
                    && omni_emby::artwork_path(managed, existing.id, true).is_file()
            } else {
                // 本次不下载/归一化封面：保留既有本地或托管路径，视为已完成，避免无意义重写。
                true
            }
        } else {
            !options.download_artwork
        };
        Ok(metadata_ok && artwork_ok)
    }

    /// 下载并写入单个条目的托管封面/背景图（严格容器校验 + fd-relative 原子写盘）。
    ///
    /// 返回 `(poster_path, backdrop_path, poster_written, backdrop_written, errors)`。
    async fn store_managed_artwork(
        &self,
        media: Option<&MediaInfo>,
        options: &ScrapeOptions,
        item_id: i64,
        managed: &Path,
        existing_poster: Option<String>,
        existing_backdrop: Option<String>,
    ) -> (Option<String>, Option<String>, bool, bool, Vec<String>) {
        let poster_disk = omni_emby::artwork_path(managed, item_id, false);
        let backdrop_disk = omni_emby::artwork_path(managed, item_id, true);
        let mut errors = Vec::new();
        let mut poster_path = existing_poster;
        let mut backdrop_path = existing_backdrop;
        let mut poster_written = false;
        let mut backdrop_written = false;
        let poster_exists = poster_disk.is_file();
        let backdrop_exists = backdrop_disk.is_file();
        if !options.download_artwork {
            if poster_exists {
                poster_path = Some(poster_disk.to_string_lossy().into_owned());
            }
            if backdrop_exists {
                backdrop_path = Some(backdrop_disk.to_string_lossy().into_owned());
            }
            return (poster_path, backdrop_path, false, false, errors);
        }
        if !options.overwrite_artwork && poster_exists && backdrop_exists {
            return (
                Some(poster_disk.to_string_lossy().into_owned()),
                Some(backdrop_disk.to_string_lossy().into_owned()),
                false,
                false,
                errors,
            );
        }
        let need_poster = options.overwrite_artwork || !poster_exists;
        let need_backdrop = options.overwrite_artwork || !backdrop_exists;
        let mut poster_bytes: Option<Vec<u8>> = None;
        let mut backdrop_bytes: Option<Vec<u8>> = None;
        if need_poster {
            if let Some(url) = media_artwork_url(media, true) {
                match self.download_artwork(&url).await {
                    Ok(bytes) => {
                        if validate_image(&bytes).is_none() {
                            errors.push("海报图片校验失败（仅支持 JPEG/PNG/WebP）".to_owned());
                        } else {
                            poster_bytes = Some(bytes);
                        }
                    }
                    Err(error) => errors.push(format!("下载海报失败: {error}")),
                }
            }
        }
        if need_backdrop {
            if let Some(url) = media_artwork_url(media, false) {
                match self.download_artwork(&url).await {
                    Ok(bytes) => {
                        if validate_image(&bytes).is_none() {
                            errors.push("背景图图片校验失败（仅支持 JPEG/PNG/WebP）".to_owned());
                        } else {
                            backdrop_bytes = Some(bytes);
                        }
                    }
                    Err(error) => errors.push(format!("下载背景图失败: {error}")),
                }
            }
        }
        if let Some(bytes) = poster_bytes.as_deref() {
            match crate::managed::write_validated_artwork(managed, item_id, Some(bytes), None) {
                Ok((true, _)) => {
                    poster_written = true;
                    poster_path = Some(poster_disk.to_string_lossy().into_owned());
                }
                Ok(_) => {}
                Err(error) => errors.push(format!("写入海报失败: {error}")),
            }
        } else if poster_exists {
            poster_path = Some(poster_disk.to_string_lossy().into_owned());
        }
        if let Some(bytes) = backdrop_bytes.as_deref() {
            match crate::managed::write_validated_artwork(managed, item_id, None, Some(bytes)) {
                Ok((_, true)) => {
                    backdrop_written = true;
                    backdrop_path = Some(backdrop_disk.to_string_lossy().into_owned());
                }
                Ok(_) => {}
                Err(error) => errors.push(format!("写入背景图失败: {error}")),
            }
        } else if backdrop_exists {
            backdrop_path = Some(backdrop_disk.to_string_lossy().into_owned());
        }
        (
            poster_path,
            backdrop_path,
            poster_written,
            backdrop_written,
            errors,
        )
    }

    /// 查找 Episode 所属的 Series（经过 Season 父级）。
    async fn find_parent_series(
        &self,
        item: &LibraryItem,
    ) -> Result<Option<LibraryItem>, ScrapeError> {
        let Some(parent_id) = item.parent_id else {
            return Ok(None);
        };
        let Some(parent) = self.library.get_item(parent_id).await? else {
            return Ok(None);
        };
        if parent.item_type == LibraryItemType::Series {
            return Ok(Some(parent));
        }
        if parent.item_type != LibraryItemType::Season {
            return Ok(None);
        }
        let Some(series_id) = parent.parent_id else {
            return Ok(None);
        };
        Ok(self
            .library
            .get_item(series_id)
            .await?
            .filter(|series| series.item_type == LibraryItemType::Series))
    }

    /// 自动刮削下的锁定电影：保留身份/层级，仅按既有 TMDB ID 补齐缺失的托管封面变体。
    async fn process_locked_movie_managed(
        &self,
        root: &AllowedRoot,
        candidate: Candidate,
        existing: LibraryItem,
        options: &ScrapeOptions,
    ) -> ScrapeItemReport {
        let mut item = base_item(&candidate, MediaType::Movie, None, None);
        item.title = Some(existing.title.clone());
        item.year = existing.year.map(|year| year.to_string());
        item.tmdb_id = existing
            .tmdb_id
            .as_deref()
            .and_then(|value| value.trim().parse::<i64>().ok());
        if options.dry_run {
            finish_item(&mut item, &[], true);
            return item;
        }
        let mut errors: Vec<String> = Vec::new();
        if root.root_id.is_none() {
            errors.push("managed 模式仅支持已配置的媒体库根目录".to_owned());
            finish_item(&mut item, &errors, false);
            return item;
        }
        let managed = match self.managed_dir() {
            Ok(dir) => dir,
            Err(error) => {
                errors.push(error.to_string());
                finish_item(&mut item, &errors, false);
                return item;
            }
        };
        let poster_disk = omni_emby::artwork_path(&managed, existing.id, false);
        let backdrop_disk = omni_emby::artwork_path(&managed, existing.id, true);
        let needs_artwork = options.download_artwork
            && (options.overwrite_artwork || !poster_disk.is_file() || !backdrop_disk.is_file());
        let mut media: Option<MediaInfo> = None;
        if needs_artwork {
            if let Some(tmdb_id) = existing
                .tmdb_id
                .as_deref()
                .and_then(|value| value.trim().parse::<i64>().ok())
                .filter(|id| *id > 0)
            {
                let (fetched, media_error) = self
                    .fetch_media(&candidate.meta, MediaType::Movie, Some(tmdb_id))
                    .await;
                if let Some(error) = media_error {
                    errors.push(error);
                } else {
                    media = fetched;
                }
            }
        }
        let existing_poster = existing.poster_path.clone();
        let existing_backdrop = existing.backdrop_path.clone();
        let (poster_path, backdrop_path, poster_written, fanart_written, artwork_errors) = self
            .store_managed_artwork(
                media.as_ref(),
                options,
                existing.id,
                &managed,
                existing_poster,
                existing_backdrop,
            )
            .await;
        errors.extend(artwork_errors);
        item.poster_written = poster_written;
        item.fanart_written = fanart_written;
        let update = crate::managed::identity_preserving(
            &existing,
            existing.parent_id,
            existing.item_type,
            existing.season_number,
            existing.episode_number,
            poster_path,
            backdrop_path,
            existing.metadata_locked,
        );
        let baseline = crate::managed::identity_preserving(
            &existing,
            existing.parent_id,
            existing.item_type,
            existing.season_number,
            existing.episode_number,
            existing.poster_path.clone(),
            existing.backdrop_path.clone(),
            existing.metadata_locked,
        );
        if update != baseline {
            match self
                .library
                .update_identity_locked(existing.id, &update)
                .await
            {
                Ok(Some(_)) => item.metadata_written = true,
                Ok(None) => errors.push("更新媒体条目失败：条目不存在".to_owned()),
                Err(error) => errors.push(format!(
                    "更新媒体条目失败: {}",
                    sanitize_error(&error.to_string())
                )),
            }
        }
        finish_item(&mut item, &errors, false);
        item
    }

    /// 自动刮削下的锁定 Episode：不重挂、不改季集号，仅按既有 TMDB ID 补齐缺失封面。
    async fn process_locked_episode_managed(
        &self,
        root: &AllowedRoot,
        candidate: Candidate,
        existing: LibraryItem,
        options: &ScrapeOptions,
    ) -> ScrapeItemReport {
        let mut item = base_item(
            &candidate,
            MediaType::Tv,
            existing.season_number.or(candidate.season),
            existing.episode_number.or(candidate.episode),
        );
        item.title = Some(existing.title.clone());
        item.year = existing.year.map(|year| year.to_string());
        item.tmdb_id = existing
            .tmdb_id
            .as_deref()
            .and_then(|value| value.trim().parse::<i64>().ok());
        if options.dry_run {
            finish_item(&mut item, &[], true);
            return item;
        }
        let mut errors: Vec<String> = Vec::new();
        if root.root_id.is_none() {
            errors.push("managed 模式仅支持已配置的媒体库根目录".to_owned());
            finish_item(&mut item, &errors, false);
            return item;
        }
        let managed = match self.managed_dir() {
            Ok(dir) => dir,
            Err(error) => {
                errors.push(error.to_string());
                finish_item(&mut item, &errors, false);
                return item;
            }
        };
        let series = match self.find_parent_series(&existing).await {
            Ok(series) => series
                .filter(|series| series.tmdb_id.is_some() && series.tmdb_id == existing.tmdb_id),
            Err(error) => {
                errors.push(format!(
                    "查询父级剧集失败: {}",
                    sanitize_error(&error.to_string())
                ));
                None
            }
        };
        let poster_disk = omni_emby::artwork_path(&managed, existing.id, false);
        let backdrop_disk = omni_emby::artwork_path(&managed, existing.id, true);
        let episode_needs_artwork = options.download_artwork
            && (options.overwrite_artwork || !poster_disk.is_file() || !backdrop_disk.is_file());
        let series_needs_artwork = options.download_artwork
            && series.as_ref().is_some_and(|series| {
                options.overwrite_artwork
                    || !omni_emby::artwork_path(&managed, series.id, false).is_file()
                    || !omni_emby::artwork_path(&managed, series.id, true).is_file()
            });
        let mut media: Option<MediaInfo> = None;
        if episode_needs_artwork || series_needs_artwork {
            if let Some(tmdb_id) = existing
                .tmdb_id
                .as_deref()
                .and_then(|value| value.trim().parse::<i64>().ok())
                .filter(|id| *id > 0)
            {
                let (fetched, media_error) = self
                    .fetch_media(&candidate.meta, MediaType::Tv, Some(tmdb_id))
                    .await;
                if let Some(error) = media_error {
                    errors.push(error);
                } else {
                    media = fetched;
                }
            }
        }
        let existing_poster = existing.poster_path.clone();
        let existing_backdrop = existing.backdrop_path.clone();
        let (poster_path, backdrop_path, poster_written, fanart_written, artwork_errors) = self
            .store_managed_artwork(
                media.as_ref(),
                options,
                existing.id,
                &managed,
                existing_poster,
                existing_backdrop,
            )
            .await;
        errors.extend(artwork_errors);
        item.poster_written = poster_written;
        item.fanart_written = fanart_written;
        if let Some(series) = series.as_ref() {
            if options.download_artwork {
                let series_poster = series.poster_path.clone();
                let series_backdrop = series.backdrop_path.clone();
                let (new_poster, new_backdrop, _, _, series_errors) = self
                    .store_managed_artwork(
                        media.as_ref(),
                        options,
                        series.id,
                        &managed,
                        series_poster,
                        series_backdrop,
                    )
                    .await;
                errors.extend(series_errors);
                if new_poster != series.poster_path || new_backdrop != series.backdrop_path {
                    let update = crate::managed::identity_preserving(
                        series,
                        series.parent_id,
                        series.item_type,
                        series.season_number,
                        series.episode_number,
                        new_poster,
                        new_backdrop,
                        series.metadata_locked,
                    );
                    match self
                        .library
                        .update_identity_locked(series.id, &update)
                        .await
                    {
                        Ok(Some(_)) => {}
                        Ok(None) => errors.push("更新虚拟剧集封面失败：条目不存在".to_owned()),
                        Err(error) => errors.push(format!(
                            "更新虚拟剧集封面失败: {}",
                            sanitize_error(&error.to_string())
                        )),
                    }
                }
            }
        }
        let update = crate::managed::identity_preserving(
            &existing,
            existing.parent_id,
            existing.item_type,
            existing.season_number,
            existing.episode_number,
            poster_path,
            backdrop_path,
            existing.metadata_locked,
        );
        let baseline = crate::managed::identity_preserving(
            &existing,
            existing.parent_id,
            existing.item_type,
            existing.season_number,
            existing.episode_number,
            existing.poster_path.clone(),
            existing.backdrop_path.clone(),
            existing.metadata_locked,
        );
        if update != baseline {
            match self
                .library
                .update_identity_locked(existing.id, &update)
                .await
            {
                Ok(Some(_)) => item.metadata_written = true,
                Ok(None) => errors.push("更新媒体条目失败：条目不存在".to_owned()),
                Err(error) => errors.push(format!(
                    "更新媒体条目失败: {}",
                    sanitize_error(&error.to_string())
                )),
            }
        }
        finish_item(&mut item, &errors, false);
        item
    }

    /// 托管模式刮削电影：元数据直接写 SQLite，封面写 `artwork/{item_id}/`，源目录零写入。
    async fn process_movie_managed(
        &self,
        root: &AllowedRoot,
        candidate: Candidate,
        options: &ScrapeOptions,
    ) -> ScrapeItemReport {
        // 自动刮削（无显式 tmdb_id）下已锁定条目保持身份/层级，仅按既有 tmdb_id 补缺失封面。
        if options.tmdb_id.is_none() {
            if let Some(root_id) = root.root_id {
                let path = candidate_item_path(&candidate.path);
                match self.library.find_item_by_path(root_id, &path).await {
                    Ok(Some(existing)) if existing.metadata_locked => {
                        return self
                            .process_locked_movie_managed(root, candidate, existing, options)
                            .await;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let mut item = base_item(&candidate, MediaType::Movie, None, None);
                        let errors = vec![format!(
                            "查询媒体条目失败: {}",
                            sanitize_error(&error.to_string())
                        )];
                        finish_item(&mut item, &errors, false);
                        return item;
                    }
                }
            }
        }
        let mut item = base_item(&candidate, MediaType::Movie, None, None);
        let (media, media_error) = self
            .fetch_media(&candidate.meta, MediaType::Movie, options.tmdb_id)
            .await;
        item.title = Some(report_title(&candidate.meta, media.as_ref()));
        item.year = report_year(&candidate.meta, media.as_ref());
        item.tmdb_id = report_tmdb_id(media.as_ref(), options.tmdb_id);
        if let Some(error) = media_error {
            item.status = "failed".to_owned();
            item.error = Some(error);
            return item;
        }
        if options.dry_run {
            finish_item(&mut item, &[], true);
            return item;
        }
        let mut errors: Vec<String> = Vec::new();
        let Some(root_id) = root.root_id else {
            errors.push("managed 模式仅支持已配置的媒体库根目录".to_owned());
            finish_item(&mut item, &errors, false);
            return item;
        };
        let managed = match self.managed_dir() {
            Ok(dir) => dir,
            Err(error) => {
                errors.push(error.to_string());
                finish_item(&mut item, &errors, false);
                return item;
            }
        };
        let Some(media_ref) = media.as_ref() else {
            errors.push("刮削结果为空".to_owned());
            finish_item(&mut item, &errors, false);
            return item;
        };
        let path = candidate_item_path(&candidate.path);
        let existing = match self.library.find_item_by_path(root_id, &path).await {
            Ok(existing) => existing,
            Err(error) => {
                errors.push(format!(
                    "查询媒体条目失败: {}",
                    sanitize_error(&error.to_string())
                ));
                finish_item(&mut item, &errors, false);
                return item;
            }
        };
        let title = {
            let media_title = media_ref.title.trim();
            if media_title.is_empty() {
                existing
                    .as_ref()
                    .map(|row| row.title.clone())
                    .unwrap_or_else(|| report_title(&candidate.meta, None))
            } else {
                media_title.to_owned()
            }
        };
        let tmdb_id = report_tmdb_id(Some(media_ref), options.tmdb_id)
            .map(|value| value.to_string())
            .or_else(|| existing.as_ref().and_then(|row| row.tmdb_id.clone()));
        let overwrite_metadata = options.overwrite_nfo
            || options.tmdb_id.is_some()
            || existing.as_ref().is_none_or(|row| !row.metadata_locked);
        let item_id = if let Some(existing) = existing.as_ref() {
            existing.id
        } else {
            let mut draft =
                NewLibraryItem::new(root_id, LibraryItemType::Movie, title.clone(), path.clone());
            draft.original_title =
                crate::managed::trimmed_non_empty(media_ref.original_title.as_deref());
            draft.overview = crate::managed::trimmed_non_empty(media_ref.overview.as_deref());
            draft.year = crate::managed::media_year(Some(media_ref), Some(&candidate.meta.year));
            draft.tmdb_id = tmdb_id.clone();
            draft.imdb_id = crate::managed::trimmed_non_empty(media_ref.imdb_id.as_deref());
            draft.metadata_locked = true;
            match self.library.upsert_item(&draft).await {
                Ok(created) => created.id,
                Err(error) => {
                    errors.push(format!(
                        "写入媒体条目失败: {}",
                        sanitize_error(&error.to_string())
                    ));
                    finish_item(&mut item, &errors, false);
                    return item;
                }
            }
        };
        let (existing_poster, existing_backdrop) = existing
            .as_ref()
            .map(|row| (row.poster_path.clone(), row.backdrop_path.clone()))
            .unwrap_or((None, None));
        let (poster_path, backdrop_path, poster_written, fanart_written, artwork_errors) = self
            .store_managed_artwork(
                Some(media_ref),
                options,
                item_id,
                &managed,
                existing_poster,
                existing_backdrop,
            )
            .await;
        errors.extend(artwork_errors);
        item.poster_written = poster_written;
        item.fanart_written = fanart_written;
        let update = if overwrite_metadata || existing.is_none() {
            let mut update = crate::managed::identity_from_media(
                media_ref,
                None,
                LibraryItemType::Movie,
                title,
                None,
                None,
                tmdb_id,
                true,
                poster_path,
                backdrop_path,
            );
            update.premiere_date = existing
                .as_ref()
                .filter(|row| !row.metadata_locked)
                .and_then(|row| row.premiere_date.clone());
            update
        } else if let Some(existing_row) = existing.as_ref() {
            crate::managed::identity_preserving(
                existing_row,
                None,
                LibraryItemType::Movie,
                existing_row.season_number,
                existing_row.episode_number,
                poster_path,
                backdrop_path,
                true,
            )
        } else {
            crate::managed::identity_from_media(
                media_ref,
                None,
                LibraryItemType::Movie,
                title,
                None,
                None,
                tmdb_id,
                true,
                poster_path,
                backdrop_path,
            )
        };
        match self.library.update_identity_locked(item_id, &update).await {
            Ok(Some(updated)) => {
                item.metadata_written = true;
                if existing.as_ref().and_then(|row| row.parent_id) != updated.parent_id {
                    let old_parent = existing.as_ref().and_then(|row| row.parent_id);
                    if let Err(error) = crate::managed::cleanup_empty_parents(
                        &self.library,
                        self.managed_media_dir.as_deref(),
                        old_parent,
                    )
                    .await
                    {
                        errors.push(format!(
                            "清理孤儿父节点失败: {}",
                            sanitize_error(&error.to_string())
                        ));
                    }
                }
            }
            Ok(None) => errors.push("更新媒体条目失败：条目不存在".to_owned()),
            Err(error) => errors.push(format!(
                "更新媒体条目失败: {}",
                sanitize_error(&error.to_string())
            )),
        }
        finish_item(&mut item, &errors, false);
        item
    }

    /// 托管模式刮削剧集：元数据写 SQLite，按 `tmdb_id` 归并到虚拟 Series/Season 节点。
    async fn process_show_managed(
        &self,
        root: &AllowedRoot,
        _show_dir: Option<PathBuf>,
        show_meta: MetaInfo,
        episodes: Vec<Candidate>,
        options: &ScrapeOptions,
    ) -> Vec<ScrapeItemReport> {
        let mut pre_reports: Vec<ScrapeItemReport> = Vec::new();
        let mut episodes = episodes;
        // 自动刮削下已锁定 Episode 独立处理：保留既有父级/季集号，仅按既有 tmdb_id 补图。
        if options.tmdb_id.is_none() {
            if let Some(root_id) = root.root_id {
                let mut remaining = Vec::with_capacity(episodes.len());
                for candidate in episodes {
                    let path = candidate_item_path(&candidate.path);
                    match self.library.find_item_by_path(root_id, &path).await {
                        Ok(Some(existing)) if existing.metadata_locked => {
                            pre_reports.push(
                                self.process_locked_episode_managed(
                                    root, candidate, existing, options,
                                )
                                .await,
                            );
                        }
                        Ok(_) => remaining.push(candidate),
                        Err(error) => {
                            let mut item = base_item(
                                &candidate,
                                MediaType::Tv,
                                candidate.season,
                                candidate.episode,
                            );
                            let errors = vec![format!(
                                "查询媒体条目失败: {}",
                                sanitize_error(&error.to_string())
                            )];
                            finish_item(&mut item, &errors, false);
                            pre_reports.push(item);
                        }
                    }
                }
                episodes = remaining;
            }
        }
        if episodes.is_empty() {
            return pre_reports;
        }
        let (media, media_error) = self
            .fetch_media(&show_meta, MediaType::Tv, options.tmdb_id)
            .await;
        let mut items: Vec<ScrapeItemReport> = episodes
            .iter()
            .map(|candidate| {
                let mut item = base_item(
                    candidate,
                    MediaType::Tv,
                    candidate.season,
                    candidate.episode,
                );
                item.title = Some(report_title(&show_meta, media.as_ref()));
                item.year = report_year(&show_meta, media.as_ref());
                item.tmdb_id = report_tmdb_id(media.as_ref(), options.tmdb_id);
                item
            })
            .collect();
        if let Some(error) = media_error {
            for item in &mut items {
                item.status = "failed".to_owned();
                item.error = Some(error.clone());
            }
            items.extend(pre_reports);
            return items;
        }
        if options.dry_run {
            for item in &mut items {
                finish_item(item, &[], true);
            }
            items.extend(pre_reports);
            return items;
        }
        let mut show_errors: Vec<String> = Vec::new();
        let Some(root_id) = root.root_id else {
            show_errors.push("managed 模式仅支持已配置的媒体库根目录".to_owned());
            for item in &mut items {
                finish_item(item, &show_errors, false);
            }
            items.extend(pre_reports);
            return items;
        };
        let managed = match self.managed_dir() {
            Ok(dir) => dir,
            Err(error) => {
                show_errors.push(error.to_string());
                for item in &mut items {
                    finish_item(item, &show_errors, false);
                }
                items.extend(pre_reports);
                return items;
            }
        };
        let Some(media_ref) = media.as_ref() else {
            show_errors.push("刮削结果为空".to_owned());
            for item in &mut items {
                finish_item(item, &show_errors, false);
            }
            items.extend(pre_reports);
            return items;
        };
        let Some(tmdb_id) = report_tmdb_id(Some(media_ref), options.tmdb_id) else {
            show_errors.push("TMDB 未返回有效剧集 ID，无法建立虚拟剧集".to_owned());
            for item in &mut items {
                finish_item(item, &show_errors, false);
            }
            items.extend(pre_reports);
            return items;
        };
        let tmdb_str = tmdb_id.to_string();
        let series_path = virtual_series_path(&tmdb_str);
        let existing_series = match self.library.find_item_by_path(root_id, &series_path).await {
            Ok(value) => value,
            Err(error) => {
                show_errors.push(format!(
                    "查询虚拟剧集失败: {}",
                    sanitize_error(&error.to_string())
                ));
                for item in &mut items {
                    finish_item(item, &show_errors, false);
                }
                items.extend(pre_reports);
                return items;
            }
        };
        let series_poster_missing = existing_series
            .as_ref()
            .is_none_or(|series| !omni_emby::artwork_path(&managed, series.id, false).is_file());
        let series_backdrop_missing = existing_series
            .as_ref()
            .is_none_or(|series| !omni_emby::artwork_path(&managed, series.id, true).is_file());
        let need_series_poster = options.overwrite_artwork || series_poster_missing;
        let need_series_backdrop = options.overwrite_artwork || series_backdrop_missing;
        let mut poster_bytes: Option<Vec<u8>> = None;
        let mut backdrop_bytes: Option<Vec<u8>> = None;
        if options.download_artwork && need_series_poster {
            if let Some(url) = media_artwork_url(Some(media_ref), true) {
                match self.download_artwork(&url).await {
                    Ok(bytes) => {
                        if validate_image(&bytes).is_none() {
                            show_errors.push("海报图片校验失败（仅支持 JPEG/PNG/WebP）".to_owned());
                        } else {
                            poster_bytes = Some(bytes);
                        }
                    }
                    Err(error) => show_errors.push(format!("下载海报失败: {error}")),
                }
            }
        }
        if options.download_artwork && need_series_backdrop {
            if let Some(url) = media_artwork_url(Some(media_ref), false) {
                match self.download_artwork(&url).await {
                    Ok(bytes) => {
                        if validate_image(&bytes).is_none() {
                            show_errors
                                .push("背景图图片校验失败（仅支持 JPEG/PNG/WebP）".to_owned());
                        } else {
                            backdrop_bytes = Some(bytes);
                        }
                    }
                    Err(error) => show_errors.push(format!("下载背景图失败: {error}")),
                }
            }
        }
        let overwrite_series_metadata = options.overwrite_nfo || options.tmdb_id.is_some();
        let lock_series = existing_series
            .as_ref()
            .is_some_and(|series| series.metadata_locked);
        let mut season_cache: HashMap<i64, i64> = HashMap::new();
        let mut first_artwork = true;
        let mut series_item_id: Option<i64> = None;
        for (index, (candidate, item)) in episodes.iter().zip(items.iter_mut()).enumerate() {
            let mut errors = show_errors.clone();
            let season_number = candidate.season.unwrap_or(1);
            let episode_number = candidate.episode.unwrap_or(0);
            let season_id = if let Some(id) = season_cache.get(&season_number) {
                *id
            } else {
                let (art_poster, art_backdrop) = if first_artwork {
                    (poster_bytes.as_deref(), backdrop_bytes.as_deref())
                } else {
                    (None, None)
                };
                match crate::managed::ensure_virtual_tv_hierarchy(
                    &self.library,
                    root_id,
                    &tmdb_str,
                    media_ref,
                    &managed,
                    season_number,
                    overwrite_series_metadata,
                    lock_series,
                    options.overwrite_artwork,
                    art_poster,
                    art_backdrop,
                )
                .await
                {
                    Ok((series, season)) => {
                        first_artwork = false;
                        series_item_id = Some(series.id);
                        season_cache.insert(season_number, season.id);
                        season.id
                    }
                    Err(error) => {
                        errors.push(format!(
                            "建立虚拟剧集失败: {}",
                            sanitize_error(&error.to_string())
                        ));
                        finish_item(item, &errors, false);
                        continue;
                    }
                }
            };
            let episode_info = media_ref
                .seasons
                .iter()
                .find(|season| i64::from(season.season_number) == season_number)
                .and_then(|season| {
                    season.episodes.iter().find(|episode| {
                        episode
                            .episode_number
                            .is_some_and(|number| i64::from(number) == episode_number)
                    })
                });
            let title = episode_info
                .map(|info| info.name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| report_title(&show_meta, Some(media_ref)));
            let overview = episode_info
                .and_then(|info| crate::managed::trimmed_non_empty(info.overview.as_deref()))
                .or_else(|| crate::managed::trimmed_non_empty(media_ref.overview.as_deref()));
            let premiere_date = episode_info
                .and_then(|info| crate::managed::trimmed_non_empty(info.air_date.as_deref()));
            let path = candidate_item_path(&candidate.path);
            let existing = match self.library.find_item_by_path(root_id, &path).await {
                Ok(value) => value,
                Err(error) => {
                    errors.push(format!(
                        "查询媒体条目失败: {}",
                        sanitize_error(&error.to_string())
                    ));
                    finish_item(item, &errors, false);
                    continue;
                }
            };
            let overwrite_metadata = options.overwrite_nfo
                || options.tmdb_id.is_some()
                || existing.as_ref().is_none_or(|row| !row.metadata_locked);
            let item_id = if let Some(existing) = existing.as_ref() {
                existing.id
            } else {
                let mut draft = NewLibraryItem::new(
                    root_id,
                    LibraryItemType::Episode,
                    title.clone(),
                    path.clone(),
                );
                draft.parent_id = Some(season_id);
                draft.season_number = Some(season_number);
                draft.episode_number = Some(episode_number);
                draft.original_title =
                    crate::managed::trimmed_non_empty(media_ref.original_title.as_deref());
                draft.overview = overview.clone();
                draft.year = crate::managed::media_year(Some(media_ref), Some(&show_meta.year));
                draft.premiere_date = premiere_date.clone();
                draft.tmdb_id = Some(tmdb_str.clone());
                draft.imdb_id = crate::managed::trimmed_non_empty(media_ref.imdb_id.as_deref());
                draft.metadata_locked = true;
                match self.library.upsert_item(&draft).await {
                    Ok(created) => created.id,
                    Err(error) => {
                        errors.push(format!(
                            "写入媒体条目失败: {}",
                            sanitize_error(&error.to_string())
                        ));
                        finish_item(item, &errors, false);
                        continue;
                    }
                }
            };
            let existing_poster = existing
                .as_ref()
                .and_then(|row| row.poster_path.clone())
                .or_else(|| {
                    let disk = omni_emby::artwork_path(&managed, item_id, false);
                    disk.is_file().then(|| disk.to_string_lossy().into_owned())
                });
            let existing_backdrop = existing
                .as_ref()
                .and_then(|row| row.backdrop_path.clone())
                .or_else(|| {
                    let disk = omni_emby::artwork_path(&managed, item_id, true);
                    disk.is_file().then(|| disk.to_string_lossy().into_owned())
                });
            let mut poster_path = existing_poster;
            let mut backdrop_path = existing_backdrop;
            let mut poster_written = false;
            let mut fanart_written = false;
            if options.download_artwork {
                let series_art_poster = poster_bytes.clone().or_else(|| {
                    series_item_id.and_then(|id| {
                        omni_emby::read_managed_file(
                            &managed,
                            &omni_emby::artwork_relative_path(id, false),
                            omni_emby::MAX_MANAGED_IMAGE_BYTES,
                        )
                        .ok()
                    })
                });
                let series_art_backdrop = backdrop_bytes.clone().or_else(|| {
                    series_item_id.and_then(|id| {
                        omni_emby::read_managed_file(
                            &managed,
                            &omni_emby::artwork_relative_path(id, true),
                            omni_emby::MAX_MANAGED_IMAGE_BYTES,
                        )
                        .ok()
                    })
                });
                let episode_poster_disk = omni_emby::artwork_path(&managed, item_id, false);
                let episode_backdrop_disk = omni_emby::artwork_path(&managed, item_id, true);
                let poster_exists = episode_poster_disk.is_file();
                let backdrop_exists = episode_backdrop_disk.is_file();
                if !options.overwrite_artwork && poster_exists && backdrop_exists {
                    poster_path = Some(episode_poster_disk.to_string_lossy().into_owned());
                    backdrop_path = Some(episode_backdrop_disk.to_string_lossy().into_owned());
                } else {
                    let need_poster = options.overwrite_artwork || !poster_exists;
                    let need_backdrop = options.overwrite_artwork || !backdrop_exists;
                    let poster_to_write = if need_poster {
                        series_art_poster.as_deref()
                    } else {
                        None
                    };
                    let backdrop_to_write = if need_backdrop {
                        series_art_backdrop.as_deref()
                    } else {
                        None
                    };
                    if poster_to_write.is_some() || backdrop_to_write.is_some() {
                        match crate::managed::write_validated_artwork(
                            &managed,
                            item_id,
                            poster_to_write,
                            backdrop_to_write,
                        ) {
                            Ok((wrote_poster, wrote_backdrop)) => {
                                if wrote_poster {
                                    poster_written = true;
                                    poster_path =
                                        Some(episode_poster_disk.to_string_lossy().into_owned());
                                } else if poster_exists {
                                    poster_path =
                                        Some(episode_poster_disk.to_string_lossy().into_owned());
                                }
                                if wrote_backdrop {
                                    fanart_written = true;
                                    backdrop_path =
                                        Some(episode_backdrop_disk.to_string_lossy().into_owned());
                                } else if backdrop_exists {
                                    backdrop_path =
                                        Some(episode_backdrop_disk.to_string_lossy().into_owned());
                                }
                            }
                            Err(error) => errors.push(format!("写入单集封面失败: {error}")),
                        }
                    } else {
                        if poster_exists {
                            poster_path = Some(episode_poster_disk.to_string_lossy().into_owned());
                        }
                        if backdrop_exists {
                            backdrop_path =
                                Some(episode_backdrop_disk.to_string_lossy().into_owned());
                        }
                    }
                }
            }
            item.poster_written = poster_written;
            item.fanart_written = fanart_written;
            let update = if overwrite_metadata || existing.is_none() {
                let mut update = crate::managed::identity_from_media(
                    media_ref,
                    Some(season_id),
                    LibraryItemType::Episode,
                    title,
                    Some(season_number),
                    Some(episode_number),
                    Some(tmdb_str.clone()),
                    true,
                    poster_path,
                    backdrop_path,
                );
                update.overview = overview;
                update.premiere_date = premiere_date;
                update
            } else if let Some(existing_row) = existing.as_ref() {
                crate::managed::identity_preserving(
                    existing_row,
                    Some(season_id),
                    LibraryItemType::Episode,
                    Some(season_number),
                    Some(episode_number),
                    poster_path,
                    backdrop_path,
                    true,
                )
            } else {
                crate::managed::identity_from_media(
                    media_ref,
                    Some(season_id),
                    LibraryItemType::Episode,
                    title,
                    Some(season_number),
                    Some(episode_number),
                    Some(tmdb_str.clone()),
                    true,
                    poster_path,
                    backdrop_path,
                )
            };
            match self.library.update_identity_locked(item_id, &update).await {
                Ok(Some(updated)) => {
                    item.metadata_written = true;
                    if existing.as_ref().and_then(|row| row.parent_id) != updated.parent_id {
                        let old_parent = existing.as_ref().and_then(|row| row.parent_id);
                        if let Err(error) = crate::managed::cleanup_empty_parents(
                            &self.library,
                            self.managed_media_dir.as_deref(),
                            old_parent,
                        )
                        .await
                        {
                            errors.push(format!(
                                "清理孤儿父节点失败: {}",
                                sanitize_error(&error.to_string())
                            ));
                        }
                    }
                }
                Ok(None) => errors.push("更新媒体条目失败：条目不存在".to_owned()),
                Err(error) => errors.push(format!(
                    "更新媒体条目失败: {}",
                    sanitize_error(&error.to_string())
                )),
            }
            let _ = index;
            finish_item(item, &errors, false);
        }
        items.extend(pre_reports);
        items
    }

    /// 手动识别纠偏：按 TMDB ID 更新条目元数据、挂载虚拟剧集并锁定。
    pub async fn identify_item(
        &self,
        item_id: i64,
        request: IdentifyRequest,
    ) -> Result<LibraryItem, ScrapeError> {
        if !matches!(request.media_type, MediaType::Movie | MediaType::Tv) {
            return Err(ScrapeError::InvalidInput {
                field: "media_type",
                message: "media_type 仅支持 movie 或 tv".to_owned(),
            });
        }
        if request.tmdb_id <= 0 {
            return Err(ScrapeError::InvalidInput {
                field: "tmdb_id",
                message: "tmdb_id 必须为正整数".to_owned(),
            });
        }
        if request.season_number.is_some_and(|value| value < 0) {
            return Err(ScrapeError::InvalidInput {
                field: "season_number",
                message: "season_number 必须为非负整数".to_owned(),
            });
        }
        if request.episode_number.is_some_and(|value| value < 0) {
            return Err(ScrapeError::InvalidInput {
                field: "episode_number",
                message: "episode_number 必须为非负整数".to_owned(),
            });
        }
        let item = self
            .library
            .get_item(item_id)
            .await?
            .ok_or_else(|| ScrapeError::NotFound("媒体条目不存在".to_owned()))?;
        if !matches!(
            item.item_type,
            LibraryItemType::Movie | LibraryItemType::Episode
        ) {
            return Err(ScrapeError::InvalidInput {
                field: "item_id",
                message: "仅视频条目（Movie / Episode）支持手动识别".to_owned(),
            });
        }
        // TV 识别必须在引擎边界就拒绝缺失季/集号（请求缺省先沿用条目已有编号），
        // 避免 HTTP 之外的入口（MCP/内部调用）落到 `unwrap_or(0)` 静默生成 S00E00。
        if request.media_type == MediaType::Tv {
            if request.season_number.or(item.season_number).is_none() {
                return Err(ScrapeError::InvalidInput {
                    field: "season_number",
                    message: "TV 识别必须提供 season_number 或沿用条目已有季号".to_owned(),
                });
            }
            if request.episode_number.or(item.episode_number).is_none() {
                return Err(ScrapeError::InvalidInput {
                    field: "episode_number",
                    message: "TV 识别必须提供 episode_number 或沿用条目已有集号".to_owned(),
                });
            }
        }
        let root = self
            .library
            .get_root(item.root_id)
            .await?
            .ok_or_else(|| ScrapeError::NotFound("媒体库根目录不存在".to_owned()))?;
        validate_root_kind(&root)?;
        let managed = self.managed_dir()?;
        // 手动识别：校验全部通过后清空 L1（含空结果）；L2 正缓存仍直接命中，不重查上游。
        self.scraper.invalidate_all();
        let type_name = if request.media_type == MediaType::Movie {
            "movie"
        } else {
            "tv"
        };
        let media = self
            .scraper
            .detail("tmdb", &request.tmdb_id.to_string(), Some(type_name))
            .await
            .map_err(|error| {
                ScrapeError::Internal(format!(
                    "TMDB 元数据获取失败: {}",
                    sanitize_error(&error.to_string())
                ))
            })?;
        let tmdb_str = request.tmdb_id.to_string();
        let mut poster_bytes: Option<Vec<u8>> = None;
        let mut backdrop_bytes: Option<Vec<u8>> = None;
        if request.download_artwork {
            if let Some(url) = media_artwork_url(Some(&media), true) {
                if let Ok(bytes) = self.download_artwork(&url).await {
                    if validate_image(&bytes).is_some() {
                        poster_bytes = Some(bytes);
                    }
                }
            }
            if let Some(url) = media_artwork_url(Some(&media), false) {
                if let Ok(bytes) = self.download_artwork(&url).await {
                    if validate_image(&bytes).is_some() {
                        backdrop_bytes = Some(bytes);
                    }
                }
            }
        }
        let (
            item_type,
            parent_id,
            season_number,
            episode_number,
            title,
            overview,
            premiere_date,
            year,
        ) = if request.media_type == MediaType::Movie {
            let title = {
                let media_title = media.title.trim();
                if media_title.is_empty() {
                    item.title.clone()
                } else {
                    media_title.to_owned()
                }
            };
            (
                LibraryItemType::Movie,
                None,
                None,
                None,
                title,
                crate::managed::trimmed_non_empty(media.overview.as_deref()),
                None,
                crate::managed::media_year(Some(&media), None),
            )
        } else {
            let season_number = request.season_number.or(item.season_number).unwrap_or(0);
            let episode_number = request.episode_number.or(item.episode_number).unwrap_or(0);
            let (_, season_item) = crate::managed::ensure_virtual_tv_hierarchy(
                &self.library,
                item.root_id,
                &tmdb_str,
                &media,
                &managed,
                season_number,
                true,
                request.lock,
                true,
                poster_bytes.as_deref(),
                backdrop_bytes.as_deref(),
            )
            .await?;
            let episode_info = media
                .seasons
                .iter()
                .find(|season| i64::from(season.season_number) == season_number)
                .and_then(|season| {
                    season.episodes.iter().find(|episode| {
                        episode
                            .episode_number
                            .is_some_and(|number| i64::from(number) == episode_number)
                    })
                });
            let title = episode_info
                .map(|info| info.name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let media_title = media.title.trim();
                    if media_title.is_empty() {
                        Some(item.title.clone())
                    } else {
                        Some(media_title.to_owned())
                    }
                })
                .unwrap_or_else(|| item.title.clone());
            let overview = episode_info
                .and_then(|info| crate::managed::trimmed_non_empty(info.overview.as_deref()))
                .or_else(|| crate::managed::trimmed_non_empty(media.overview.as_deref()));
            let premiere_date = episode_info
                .and_then(|info| crate::managed::trimmed_non_empty(info.air_date.as_deref()));
            (
                LibraryItemType::Episode,
                Some(season_item.id),
                Some(season_number),
                Some(episode_number),
                title,
                overview,
                premiere_date,
                crate::managed::media_year(Some(&media), None),
            )
        };
        let mut poster_path = item.poster_path.clone().or_else(|| {
            let disk = omni_emby::artwork_path(&managed, item.id, false);
            disk.is_file().then(|| disk.to_string_lossy().into_owned())
        });
        let mut backdrop_path = item.backdrop_path.clone().or_else(|| {
            let disk = omni_emby::artwork_path(&managed, item.id, true);
            disk.is_file().then(|| disk.to_string_lossy().into_owned())
        });
        if request.download_artwork && (poster_bytes.is_some() || backdrop_bytes.is_some()) {
            let (poster_written, backdrop_written) = crate::managed::write_validated_artwork(
                &managed,
                item.id,
                poster_bytes.as_deref(),
                backdrop_bytes.as_deref(),
            )
            .map_err(ScrapeError::Internal)?;
            if poster_written {
                poster_path = Some(
                    omni_emby::artwork_path(&managed, item.id, false)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            if backdrop_written {
                backdrop_path = Some(
                    omni_emby::artwork_path(&managed, item.id, true)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        let update = LibraryIdentityUpdate {
            parent_id,
            item_type,
            sort_title: title.trim().to_lowercase(),
            title,
            original_title: crate::managed::trimmed_non_empty(media.original_title.as_deref()),
            overview,
            year,
            premiere_date,
            season_number,
            episode_number,
            tmdb_id: Some(tmdb_str),
            imdb_id: crate::managed::trimmed_non_empty(media.imdb_id.as_deref()),
            poster_path,
            backdrop_path,
            poster_url: None,
            backdrop_url: None,
            metadata_locked: request.lock,
        };
        let old_parent = item.parent_id;
        let updated = self
            .library
            .update_identity_locked(item.id, &update)
            .await?
            .ok_or_else(|| ScrapeError::NotFound("媒体条目不存在".to_owned()))?;
        if old_parent != updated.parent_id {
            crate::managed::cleanup_empty_parents(
                &self.library,
                self.managed_media_dir.as_deref(),
                old_parent,
            )
            .await?;
        }
        Ok(updated)
    }

    fn private_artwork_allowed(&self) -> bool {
        if self.artwork_allow_private.load(Ordering::SeqCst) {
            return true;
        }
        std::env::var("OMNIPILOT_ALLOW_PRIVATE_ARTWORK")
            .or_else(|_| std::env::var("OMNIPILOT_ALLOW_PRIVATE_SCRAPE_ARTWORK"))
            .or_else(|_| std::env::var("OMNIPILOT_SCRAPE_ALLOW_PRIVATE_ARTWORK"))
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes"))
    }

    async fn download_artwork(&self, raw: &str) -> Result<Vec<u8>, String> {
        let allow_private = self.private_artwork_allowed();
        let url = nfo::artwork_url_with_policy(raw, allow_private)
            .ok_or_else(|| "图片地址不合法或未通过公网地址校验".to_owned())?;
        let addrs = nfo::artwork_resolved_addrs(&url, allow_private)
            .await
            .ok_or_else(|| "图片域名解析失败或指向非公网地址".to_owned())?;
        let host = match url.host() {
            Some(url::Host::Domain(domain)) => Some(domain.to_owned()),
            _ => None,
        };
        let bytes = self
            .http
            .get_bytes_pinned_with_limit(
                ProviderKind::Tmdb,
                &url,
                host.as_deref(),
                &addrs,
                &[],
                ARTWORK_TIMEOUT,
                &[],
                MAX_ARTWORK_BYTES,
            )
            .await
            .map_err(|error| match error {
                omni_clients::ClientError::ResponseTooLarge { .. } => {
                    "图片响应超过 16 MiB 上限".to_owned()
                }
                other => format!("图片下载失败: {}", sanitize_error(&other.to_string())),
            })?;
        if bytes.is_empty() {
            return Err("图片响应为空".to_owned());
        }
        if bytes.len() > MAX_ARTWORK_BYTES {
            return Err("图片响应超过 16 MiB 上限".to_owned());
        }
        if validate_image(&bytes).is_none() {
            return Err("图片内容不是有效的 JPEG/PNG/WebP".to_owned());
        }
        Ok(bytes)
    }

    async fn write_file(
        &self,
        root_path: &Path,
        target: &Path,
        bytes: &[u8],
    ) -> Result<(), String> {
        let root_path = root_path.to_path_buf();
        let target = target.to_path_buf();
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || write_file_sync(&root_path, &target, &bytes))
            .await
            .map_err(|error| format!("写入任务失败: {error}"))?
    }

    async fn resolve_target(&self, raw_path: &str) -> Result<ResolvedTarget, ScrapeError> {
        let raw = validate_raw_path(raw_path)?;
        if std::fs::symlink_metadata(&raw).is_err() {
            return Err(ScrapeError::NotFound("目标路径不存在或无法访问".to_owned()));
        }
        let roots = self.collect_allowed_roots().await?;
        let mut saw_symlink = false;
        for root in roots {
            match resolve_within_root(&raw, &root.path) {
                RootMatch::Matched(target) => {
                    let relative = target
                        .strip_prefix(&root.path)
                        .map(path_to_slash)
                        .unwrap_or_default();
                    let target_path = if relative.is_empty() {
                        root.display_name.clone()
                    } else {
                        relative
                    };
                    return Ok(ResolvedTarget {
                        root,
                        target,
                        target_path,
                    });
                }
                RootMatch::Symlink => saw_symlink = true,
                RootMatch::NotUnder => {}
            }
        }
        if saw_symlink {
            Err(ScrapeError::Forbidden(
                "目标路径包含符号链接或指向符号链接，已拒绝访问".to_owned(),
            ))
        } else {
            Err(ScrapeError::Forbidden(
                "目标路径不在允许的媒体库根目录或监控目录内".to_owned(),
            ))
        }
    }

    async fn collect_allowed_roots(&self) -> Result<Vec<AllowedRoot>, ScrapeError> {
        let mut roots = Vec::new();
        for root in self.library.list_roots().await? {
            if !root.enabled
                || !matches!(
                    root.kind,
                    LibraryRootKind::Movies | LibraryRootKind::TvShows | LibraryRootKind::Mixed
                )
            {
                continue;
            }
            let Some(path) = safe_root_dir(Path::new(&root.path)) else {
                continue;
            };
            roots.push(AllowedRoot {
                path,
                display_name: display_name_or(&root.name, "媒体库"),
                root_id: Some(root.id),
                root_kind: Some(root.kind),
                media_type: None,
            });
        }
        for watch in self.watch_directories.list_active().await? {
            let Some(path) = safe_root_dir(Path::new(&watch.target_dir)) else {
                continue;
            };
            roots.push(AllowedRoot {
                path,
                display_name: display_name_or(&watch.name, "监控目录"),
                root_id: None,
                root_kind: None,
                media_type: watch.media_type,
            });
        }
        roots.sort_by(|left, right| {
            right
                .root_id
                .is_some()
                .cmp(&left.root_id.is_some())
                .then_with(|| {
                    right
                        .path
                        .as_os_str()
                        .len()
                        .cmp(&left.path.as_os_str().len())
                })
        });
        Ok(roots)
    }
}

#[derive(Debug, Clone)]
struct AllowedRoot {
    path: PathBuf,
    display_name: String,
    root_id: Option<i64>,
    root_kind: Option<LibraryRootKind>,
    media_type: Option<MediaType>,
}

struct ResolvedTarget {
    root: AllowedRoot,
    target: PathBuf,
    target_path: String,
}

#[derive(Debug, Clone)]
struct Candidate {
    path: PathBuf,
    relative_path: String,
    meta: MetaInfo,
    media_type: MediaType,
    season: Option<i64>,
    episode: Option<i64>,
    show_dir: Option<PathBuf>,
    show_meta: Option<MetaInfo>,
}

enum WorkUnit {
    Movie(Box<Candidate>),
    Show {
        show_dir: Option<PathBuf>,
        show_meta: Box<MetaInfo>,
        episodes: Vec<Candidate>,
    },
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ShowKey {
    Directory(PathBuf),
    DirectEpisode(PathBuf),
}

#[derive(Default)]
struct ArtworkCoordinator {
    flights: Mutex<std::collections::HashMap<PathBuf, ArtworkFlight>>,
    written: Mutex<HashSet<PathBuf>>,
}

type ArtworkFlight = Arc<tokio::sync::Mutex<Option<Result<(), String>>>>;

impl ArtworkCoordinator {
    fn flight(&self, target: &Path) -> ArtworkFlight {
        let key = normalize_target_key(target);
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            flights
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None))),
        )
    }

    fn mark_written(&self, target: &Path) {
        let key = normalize_target_key(target);
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        written.insert(key);
    }

    fn written_count(&self) -> usize {
        self.written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

fn normalize_target_key(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => normalized.push(Path::new("/")),
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::Normal(part) => normalized.push(part),
            Component::CurDir | Component::ParentDir => {}
        }
    }
    normalized
}

enum RootMatch {
    Matched(PathBuf),
    NotUnder,
    Symlink,
}

fn validate_options(options: ScrapeOptions) -> Result<ScrapeOptions, ScrapeError> {
    if let Some(media_type) = options.media_type {
        if !matches!(media_type, MediaType::Movie | MediaType::Tv) {
            return Err(ScrapeError::InvalidInput {
                field: "media_type",
                message: "media_type 仅支持 movie 或 tv".to_owned(),
            });
        }
    }
    if let Some(tmdb_id) = options.tmdb_id {
        if tmdb_id <= 0 {
            return Err(ScrapeError::InvalidInput {
                field: "tmdb_id",
                message: "tmdb_id 必须为正整数".to_owned(),
            });
        }
    }
    if options.limit == 0 || options.limit > MAX_SCRAPE_LIMIT {
        return Err(ScrapeError::InvalidInput {
            field: "limit",
            message: format!("limit 必须在 1..={MAX_SCRAPE_LIMIT} 之间"),
        });
    }
    Ok(options)
}

fn validate_root_kind(root: &LibraryRoot) -> Result<(), ScrapeError> {
    match root.kind {
        LibraryRootKind::Movies | LibraryRootKind::TvShows | LibraryRootKind::Mixed => Ok(()),
        LibraryRootKind::Music => Err(ScrapeError::InvalidInput {
            field: "kind",
            message:
                "音乐库请使用 /api/v1/music/* 接口；原地影视刮削仅支持电影库、剧集库与混合影视库"
                    .to_owned(),
        }),
        LibraryRootKind::Audiobooks => Err(ScrapeError::InvalidInput {
            field: "kind",
            message: "有声书库不支持原地影视刮削；音乐库请使用 /api/v1/music/* 接口".to_owned(),
        }),
    }
}

fn validate_raw_path(raw: &str) -> Result<PathBuf, ScrapeError> {
    if raw.trim().is_empty() {
        return Err(ScrapeError::InvalidInput {
            field: "path",
            message: "path 不能为空".to_owned(),
        });
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(ScrapeError::InvalidInput {
            field: "path",
            message: format!("path 长度不能超过 {MAX_PATH_BYTES} 字节"),
        });
    }
    if raw.chars().any(char::is_control) {
        return Err(ScrapeError::InvalidInput {
            field: "path",
            message: "path 不能包含 NUL 或其它控制字符".to_owned(),
        });
    }
    if raw.starts_with("//") || raw.starts_with("\\\\") {
        return Err(ScrapeError::InvalidInput {
            field: "path",
            message: "不支持 UNC 或设备路径".to_owned(),
        });
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(ScrapeError::InvalidInput {
            field: "path",
            message: "path 必须是绝对路径".to_owned(),
        });
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(ScrapeError::InvalidInput {
                    field: "path",
                    message: "path 不能包含上级目录（..）".to_owned(),
                });
            }
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                if matches!(
                    prefix.kind(),
                    Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                        | Prefix::DeviceNS(..)
                        | Prefix::Verbatim(..)
                ) {
                    return Err(ScrapeError::InvalidInput {
                        field: "path",
                        message: "不支持 UNC 或设备路径".to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(path.to_path_buf())
}

fn safe_root_dir(path: &Path) -> Option<PathBuf> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return None;
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    let canonical_metadata = std::fs::symlink_metadata(&canonical).ok()?;
    if canonical_metadata.file_type().is_symlink() || !canonical_metadata.is_dir() {
        return None;
    }
    Some(canonical)
}

#[cfg(unix)]
fn resolve_within_root(raw: &Path, root: &Path) -> RootMatch {
    let mut current = PathBuf::new();
    let mut resolved = PathBuf::new();
    let mut inside_root = false;
    let mut components = raw.components().peekable();
    while let Some(component) = components.next() {
        let is_last = components.peek().is_none();
        match component {
            Component::RootDir => {
                current.push(Path::new("/"));
                resolved.push(Path::new("/"));
            }
            Component::CurDir => continue,
            Component::ParentDir | Component::Prefix(_) => return RootMatch::NotUnder,
            Component::Normal(part) => {
                current.push(part);
                let candidate = current.clone();
                let metadata = match std::fs::symlink_metadata(&candidate) {
                    Ok(metadata) => metadata,
                    Err(_) => return RootMatch::NotUnder,
                };
                if metadata.file_type().is_symlink() {
                    if inside_root || is_last {
                        return RootMatch::Symlink;
                    }
                    let canonical = match std::fs::canonicalize(&candidate) {
                        Ok(canonical) => canonical,
                        Err(_) => return RootMatch::NotUnder,
                    };
                    if !root.starts_with(&canonical) {
                        return RootMatch::NotUnder;
                    }
                    resolved = canonical;
                    if resolved == root {
                        inside_root = true;
                    }
                    continue;
                }
                resolved.push(part);
                if inside_root {
                    if !resolved.starts_with(root) {
                        return RootMatch::NotUnder;
                    }
                } else if resolved == root {
                    inside_root = true;
                } else if root.starts_with(&resolved) {
                    // 仍位于允许根目录的祖先路径上
                } else if resolved.starts_with(root) {
                    inside_root = true;
                } else {
                    return RootMatch::NotUnder;
                }
            }
        }
    }
    if resolved == root || resolved.starts_with(root) {
        RootMatch::Matched(resolved)
    } else {
        RootMatch::NotUnder
    }
}

#[cfg(not(unix))]
fn resolve_within_root(raw: &Path, root: &Path) -> RootMatch {
    let canonical = match std::fs::canonicalize(raw) {
        Ok(canonical) => canonical,
        Err(_) => return RootMatch::NotUnder,
    };
    if canonical != root && !canonical.starts_with(root) {
        return RootMatch::NotUnder;
    }
    let relative = canonical.strip_prefix(root).unwrap_or(Path::new(""));
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => return RootMatch::Symlink,
                Ok(_) => {}
                Err(_) => return RootMatch::NotUnder,
            }
        }
    }
    RootMatch::Matched(canonical)
}

fn collect_video_candidates(
    target: &Path,
    root: &Path,
) -> Result<(Vec<PathBuf>, bool), ScrapeError> {
    let metadata = std::fs::symlink_metadata(target).map_err(|error| {
        ScrapeError::NotFound(format!("目标路径不存在或无法访问（{:?}）", error.kind()))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ScrapeError::Forbidden(
            "目标路径是符号链接，已拒绝访问".to_owned(),
        ));
    }
    if metadata.is_file() {
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if !crate::transfer::is_media_file_name(name) {
            return Err(ScrapeError::InvalidInput {
                field: "path",
                message: "目标文件不是受支持的视频格式".to_owned(),
            });
        }
        return Ok((vec![target.to_path_buf()], false));
    }
    if !metadata.is_dir() {
        return Err(ScrapeError::InvalidInput {
            field: "path",
            message: "目标路径不是普通文件或目录".to_owned(),
        });
    }
    if !target.starts_with(root) {
        return Err(ScrapeError::Forbidden(
            "目标路径不在允许的媒体库根目录内".to_owned(),
        ));
    }
    let mut output = Vec::new();
    let mut truncated = false;
    let mut scanned_files = 0_usize;
    walk_video_dir(target, 0, &mut scanned_files, &mut output, &mut truncated);
    output.sort();
    Ok((output, truncated))
}

fn walk_video_dir(
    directory: &Path,
    depth: usize,
    scanned_files: &mut usize,
    output: &mut Vec<PathBuf>,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        *truncated = true;
        return;
    };
    let mut collected = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => collected.push(entry),
            Err(_) => *truncated = true,
        }
    }
    collected.sort_by_key(|entry| entry.file_name());
    for entry in collected {
        if *truncated {
            return;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                *truncated = true;
                continue;
            }
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if depth < MAX_SCRAPE_DEPTH {
                walk_video_dir(&path, depth + 1, scanned_files, output, truncated);
            } else {
                *truncated = true;
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        if *scanned_files >= MAX_SCRAPE_SCAN_FILES {
            *truncated = true;
            return;
        }
        *scanned_files += 1;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            *truncated = true;
            continue;
        };
        if !crate::transfer::is_media_file_name(&name) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                *truncated = true;
                continue;
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        output.push(path);
    }
}

fn build_candidate(
    path: &Path,
    resolved: &ResolvedTarget,
    options: &ScrapeOptions,
) -> Result<Option<Candidate>, ScrapeError> {
    let relative = path.strip_prefix(&resolved.root.path).unwrap_or(path);
    let relative_path = path_to_slash(relative);
    if relative_path.is_empty() {
        return Ok(None);
    }
    let video_meta = recognize_path(&relative_path, &CustomWordRules::empty());
    let media_type = infer_media_type(options, &resolved.root, &video_meta);
    if !matches!(media_type, MediaType::Movie | MediaType::Tv) {
        return Err(ScrapeError::InvalidInput {
            field: "media_type",
            message: "原地影视刮削仅支持 movie 或 tv".to_owned(),
        });
    }
    if media_type == MediaType::Movie {
        let mut meta = video_meta;
        meta.media_type = MediaType::Movie;
        return Ok(Some(Candidate {
            path: path.to_path_buf(),
            relative_path,
            meta,
            media_type,
            season: None,
            episode: None,
            show_dir: None,
            show_meta: None,
        }));
    }
    let parent = path.parent().map(Path::to_path_buf);
    let season_from_dir = parent
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .and_then(season_dir_number);
    let season = video_meta.begin_season.or(season_from_dir);
    let episode = video_meta.begin_episode;
    let root_path = &resolved.root.path;
    let show_dir = derive_show_dir(root_path, path);
    if let Some(show_dir) = show_dir.as_deref() {
        if show_dir == root_path || !show_dir.starts_with(root_path) {
            return Err(ScrapeError::Forbidden(
                "剧集目录越出允许根目录，已拒绝".to_owned(),
            ));
        }
    }
    let mut show_meta = match show_dir.as_deref() {
        Some(show_dir) => {
            let show_relative = show_dir
                .strip_prefix(root_path)
                .map(path_to_slash)
                .unwrap_or_default();
            if show_relative.is_empty() {
                video_meta.clone()
            } else {
                recognize_path(&show_relative, &CustomWordRules::empty())
            }
        }
        None => video_meta.clone(),
    };
    show_meta.media_type = MediaType::Tv;
    Ok(Some(Candidate {
        path: path.to_path_buf(),
        relative_path,
        meta: video_meta,
        media_type,
        season,
        episode,
        show_dir,
        show_meta: Some(show_meta),
    }))
}

fn infer_media_type(options: &ScrapeOptions, root: &AllowedRoot, meta: &MetaInfo) -> MediaType {
    if let Some(media_type) = options.media_type {
        return media_type;
    }
    if let Some(kind) = root.root_kind {
        match kind {
            LibraryRootKind::Movies => return MediaType::Movie,
            LibraryRootKind::TvShows => return MediaType::Tv,
            _ => {}
        }
    }
    if let Some(media_type) = root.media_type {
        if matches!(media_type, MediaType::Movie | MediaType::Tv) {
            return media_type;
        }
    }
    match meta.media_type {
        MediaType::Movie | MediaType::Tv => meta.media_type,
        _ => {
            if meta.begin_season.is_some() || meta.begin_episode.is_some() {
                MediaType::Tv
            } else {
                MediaType::Movie
            }
        }
    }
}

fn validate_tmdb_scope(
    options: &ScrapeOptions,
    candidates: &[Candidate],
) -> Result<(), ScrapeError> {
    if options.tmdb_id.is_none() || candidates.is_empty() {
        return Ok(());
    }
    let has_movie = candidates
        .iter()
        .any(|candidate| candidate.media_type == MediaType::Movie);
    let has_tv = candidates
        .iter()
        .any(|candidate| candidate.media_type == MediaType::Tv);
    if has_movie && has_tv {
        return Err(ScrapeError::InvalidInput {
            field: "tmdb_id",
            message: "指定 tmdb_id 时仅允许单一影片或单一剧集目录，当前路径混合了电影与剧集"
                .to_owned(),
        });
    }
    if has_movie && candidates.len() > 1 {
        return Err(ScrapeError::InvalidInput {
            field: "tmdb_id",
            message: "指定 tmdb_id 时仅允许单个视频文件或单一影片目录，当前目录包含多个视频文件"
                .to_owned(),
        });
    }
    if has_tv {
        let mut shows: HashSet<&Path> = HashSet::new();
        for candidate in candidates {
            if let Some(show_dir) = candidate.show_dir.as_deref() {
                shows.insert(show_dir);
            } else {
                shows.insert(candidate.path.as_path());
            }
        }
        if shows.len() > 1 {
            return Err(ScrapeError::InvalidInput {
                field: "tmdb_id",
                message: "指定 tmdb_id 时仅允许单一剧集目录，当前目录跨多个剧集目录".to_owned(),
            });
        }
    }
    Ok(())
}

fn nfo_satisfied(root: &Path, target: &Path, options: &ScrapeOptions) -> bool {
    !options.overwrite_nfo && matches!(check_output_target(root, target), Ok(true))
}

fn artwork_satisfied(root: &Path, target: &Path, options: &ScrapeOptions) -> bool {
    if !options.download_artwork {
        return true;
    }
    if options.overwrite_artwork {
        return false;
    }
    matches!(check_output_target(root, target), Ok(true))
}

fn candidate_is_complete(
    root: &AllowedRoot,
    candidate: &Candidate,
    options: &ScrapeOptions,
) -> bool {
    if options.dry_run {
        return false;
    }
    let nfo_path = nfo::nfo_path_for(&candidate.path);
    if !nfo_satisfied(&root.path, &nfo_path, options) {
        return false;
    }
    if candidate.media_type == MediaType::Movie {
        let directory = candidate
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.path.clone());
        let (poster_path, fanart_path) = nfo::artwork_paths(&directory);
        return artwork_satisfied(&root.path, &poster_path, options)
            && artwork_satisfied(&root.path, &fanart_path, options);
    }
    if let Some(show_dir) = candidate
        .show_dir
        .as_deref()
        .filter(|dir| *dir != root.path)
    {
        let tvshow_path = nfo::tvshow_nfo_path(show_dir);
        if !nfo_satisfied(&root.path, &tvshow_path, options) {
            return false;
        }
        let (poster_path, fanart_path) = nfo::artwork_paths(show_dir);
        if !artwork_satisfied(&root.path, &poster_path, options)
            || !artwork_satisfied(&root.path, &fanart_path, options)
        {
            return false;
        }
    }
    true
}

/// 候选文件在 `library_items.path` 中的规范绝对路径（与扫描器一致）。
fn candidate_item_path(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn complete_item(candidate: &Candidate, options: &ScrapeOptions) -> ScrapeItemReport {
    let (media_type, season, episode) = if candidate.media_type == MediaType::Movie {
        (MediaType::Movie, None, None)
    } else {
        (MediaType::Tv, candidate.season, candidate.episode)
    };
    let meta = if candidate.media_type == MediaType::Movie {
        &candidate.meta
    } else {
        candidate.show_meta.as_ref().unwrap_or(&candidate.meta)
    };
    let mut item = base_item(candidate, media_type, season, episode);
    item.title = Some(report_title(meta, None));
    item.year = report_year(meta, None);
    item.tmdb_id = options.tmdb_id;
    item
}

fn build_units(candidates: Vec<Candidate>) -> Vec<WorkUnit> {
    let mut units = Vec::new();
    let mut shows: BTreeMap<ShowKey, (Option<PathBuf>, MetaInfo, Vec<Candidate>)> = BTreeMap::new();
    for candidate in candidates {
        if candidate.media_type == MediaType::Movie {
            units.push(WorkUnit::Movie(Box::new(candidate)));
            continue;
        }
        let show_dir = candidate.show_dir.clone();
        let key = match show_dir.as_ref() {
            Some(dir) => ShowKey::Directory(dir.clone()),
            None => ShowKey::DirectEpisode(candidate.path.clone()),
        };
        let show_meta = candidate
            .show_meta
            .clone()
            .unwrap_or_else(|| candidate.meta.clone());
        let entry = shows
            .entry(key)
            .or_insert_with(|| (show_dir, show_meta, Vec::new()));
        entry.2.push(candidate);
    }
    for (_, (show_dir, show_meta, mut episodes)) in shows {
        episodes.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        units.push(WorkUnit::Show {
            show_dir,
            show_meta: Box::new(show_meta),
            episodes,
        });
    }
    units
}

fn base_item(
    candidate: &Candidate,
    media_type: MediaType,
    season: Option<i64>,
    episode: Option<i64>,
) -> ScrapeItemReport {
    ScrapeItemReport {
        relative_path: candidate.relative_path.clone(),
        status: "skipped".to_owned(),
        media_type,
        title: Some(report_title(&candidate.meta, None)),
        year: report_year(&candidate.meta, None),
        tmdb_id: None,
        season,
        episode,
        nfo_written: false,
        tvshow_nfo_written: false,
        poster_written: false,
        fanart_written: false,
        metadata_written: false,
        error: None,
    }
}

fn finish_item(item: &mut ScrapeItemReport, errors: &[String], dry_run: bool) {
    item.error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    item.status = if dry_run {
        if errors.is_empty() {
            "preview".to_owned()
        } else {
            "failed".to_owned()
        }
    } else if !errors.is_empty() {
        "failed".to_owned()
    } else if item.nfo_written
        || item.tvshow_nfo_written
        || item.poster_written
        || item.fanart_written
        || item.metadata_written
    {
        "scraped".to_owned()
    } else {
        "skipped".to_owned()
    };
}

fn report_title(meta: &MetaInfo, media: Option<&MediaInfo>) -> String {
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
        let title = candidate.trim();
        if !title.is_empty() {
            return title.to_owned();
        }
    }
    "Unknown".to_owned()
}

fn report_year(meta: &MetaInfo, media: Option<&MediaInfo>) -> Option<String> {
    media
        .and_then(|info| info.year.as_deref())
        .map(str::trim)
        .filter(|year| !year.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let year = meta.year.trim();
            (!year.is_empty()).then(|| year.to_owned())
        })
}

fn report_tmdb_id(media: Option<&MediaInfo>, requested: Option<i64>) -> Option<i64> {
    media
        .and_then(|info| info.tmdb_id)
        .and_then(|id| i64::try_from(id).ok())
        .or(requested)
}

pub(crate) fn media_artwork_url(media: Option<&MediaInfo>, poster: bool) -> Option<String> {
    let info = media?;
    let raw = if poster {
        info.poster_path.as_deref()
    } else {
        info.backdrop_path.as_deref()
    }?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn plan_artwork(
    root: &AllowedRoot,
    options: &ScrapeOptions,
    target: &Path,
    raw_url: Option<String>,
    label: &str,
    errors: &mut Vec<String>,
) -> Option<(String, PathBuf)> {
    if !options.download_artwork {
        return None;
    }
    let raw = raw_url?;
    match check_output_target(&root.path, target) {
        Ok(exists) => {
            if options.overwrite_artwork || !exists {
                Some((raw, target.to_path_buf()))
            } else {
                None
            }
        }
        Err(error) => {
            errors.push(format!("{label}目标不安全: {error}"));
            None
        }
    }
}

pub(crate) fn check_output_target(root_path: &Path, target: &Path) -> Result<bool, String> {
    if !target.starts_with(root_path) {
        return Err("目标路径越出允许根目录，已拒绝写入".to_owned());
    }
    let root_metadata = std::fs::symlink_metadata(root_path)
        .map_err(|error| format!("根目录不可访问（{:?}）", error.kind()))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("根目录不是安全的普通目录，已拒绝写入".to_owned());
    }
    let relative = target
        .strip_prefix(root_path)
        .map_err(|_| "目标路径越出允许根目录，已拒绝写入".to_owned())?;
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return Err("目标路径无效".to_owned());
    }
    let mut current = root_path.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return Err("目标路径包含非法路径段，已拒绝写入".to_owned());
        };
        current.push(part);
        let is_last = index + 1 == components.len();
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err("目标路径包含符号链接，已拒绝写入".to_owned());
                }
                if !is_last && !metadata.is_dir() {
                    return Err("目标父路径不是目录，已拒绝写入".to_owned());
                }
                if is_last {
                    if !metadata.is_file() {
                        return Err("目标已存在且不是普通文件，已拒绝写入".to_owned());
                    }
                    return Ok(true);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if is_last {
                    return Ok(false);
                }
                return Err("目标父目录不存在，已拒绝写入".to_owned());
            }
            Err(error) => {
                return Err(format!("目标路径不可访问（{:?}）", error.kind()));
            }
        }
    }
    Ok(false)
}

fn check_directory_target(root_path: &Path, directory: &Path) -> Result<(), String> {
    if !directory.starts_with(root_path) {
        return Err("剧集目录越出允许根目录，已拒绝写入".to_owned());
    }
    let root_metadata = std::fs::symlink_metadata(root_path)
        .map_err(|error| format!("根目录不可访问（{:?}）", error.kind()))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("根目录不是安全的普通目录，已拒绝写入".to_owned());
    }
    let relative = directory
        .strip_prefix(root_path)
        .map_err(|_| "剧集目录越出允许根目录，已拒绝写入".to_owned())?;
    let mut current = root_path.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err("剧集目录包含非法路径段，已拒绝写入".to_owned());
        };
        current.push(part);
        let metadata = std::fs::symlink_metadata(&current)
            .map_err(|error| format!("剧集目录不可访问（{:?}）", error.kind()))?;
        if metadata.file_type().is_symlink() {
            return Err("剧集目录包含符号链接，已拒绝写入".to_owned());
        }
        if !metadata.is_dir() {
            return Err("剧集目录路径不是目录，已拒绝写入".to_owned());
        }
    }
    Ok(())
}

pub(crate) fn write_file_sync(root_path: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        write_file_fd_relative(root_path, target, bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = check_output_target(root_path, target)?;
        write_atomic(target, bytes).map_err(|error| format!("{:?}", error.kind()))
    }
}

/// Unix 下以允许根目录 fd 为锚点逐段 `openat(O_NOFOLLOW)` 到达父目录，
/// 在 `parent_fd` 上创建同目录临时文件、写入并 `sync_all`，再以 `statat`
/// 校验目标不是符号链接/目录后 `renameat` 原子替换。整个写入过程不重新解析
/// 任何父目录路径，因此不存在“检查路径 → 写盘”期间父目录被替换为符号链接的
/// TOCTOU 竞态窗口。
#[cfg(unix)]
fn write_file_fd_relative(root_path: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::OwnedFd;

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};

    fn c_name(bytes: &[u8]) -> Result<CString, String> {
        CString::new(bytes).map_err(|_| "目标路径包含非法 NUL 字节".to_owned())
    }

    fn map_dir_error(error: rustix::io::Errno, label: &str) -> String {
        match error {
            rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR => {
                format!("{label}包含符号链接或不是目录，已拒绝写入")
            }
            rustix::io::Errno::NOENT => format!("{label}不存在，已拒绝写入"),
            other => format!(
                "{label}不可访问（{:?}）",
                std::io::Error::from(other).kind()
            ),
        }
    }

    fn check_existing_target(parent_fd: &OwnedFd, target_name: &CString) -> Result<(), String> {
        match rustix::fs::statat(parent_fd, target_name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                let file_type = FileType::from_raw_mode(stat.st_mode);
                if file_type.is_symlink() {
                    return Err("目标路径包含符号链接，已拒绝写入".to_owned());
                }
                if !file_type.is_file() {
                    return Err("目标已存在且不是普通文件，已拒绝写入".to_owned());
                }
                Ok(())
            }
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(error) => Err(format!(
                "目标路径不可访问（{:?}）",
                std::io::Error::from(error).kind()
            )),
        }
    }

    fn finish_temp_file(
        file: std::fs::File,
        parent_fd: &OwnedFd,
        tmp_name: &CString,
        target_name: &CString,
        bytes: &[u8],
    ) -> Result<(), String> {
        let mut file = file;
        file.write_all(bytes)
            .map_err(|error| format!("写入临时文件失败（{:?}）", error.kind()))?;
        file.sync_all()
            .map_err(|error| format!("同步临时文件失败（{:?}）", error.kind()))?;
        drop(file);
        check_existing_target(parent_fd, target_name)?;
        rustix::fs::renameat(
            parent_fd,
            tmp_name.as_c_str(),
            parent_fd,
            target_name.as_c_str(),
        )
        .map_err(|error| {
            format!(
                "替换目标文件失败（{:?}）",
                std::io::Error::from(error).kind()
            )
        })
    }

    let relative = target
        .strip_prefix(root_path)
        .map_err(|_| "目标路径越出允许根目录，已拒绝写入".to_owned())?;
    let mut parts: Vec<&OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return Err("目标路径包含非法路径段，已拒绝写入".to_owned()),
        }
    }
    let (target_name, directories) = parts
        .split_last()
        .ok_or_else(|| "目标路径无效".to_owned())?;
    let target_name = c_name(target_name.as_bytes())?;
    let root_name = c_name(root_path.as_os_str().as_bytes())?;
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent_fd = rustix::fs::openat(
        rustix::fs::CWD,
        root_name.as_c_str(),
        dir_flags,
        Mode::empty(),
    )
    .map_err(|error| map_dir_error(error, "根目录"))?;
    for directory in directories {
        let name = c_name(directory.as_bytes())?;
        parent_fd = rustix::fs::openat(&parent_fd, name.as_c_str(), dir_flags, Mode::empty())
            .map_err(|error| map_dir_error(error, "目标父目录"))?;
    }
    check_existing_target(&parent_fd, &target_name)?;

    let create_flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut created: Option<(std::fs::File, CString)> = None;
    for _ in 0..32 {
        let name = temp_file_name();
        let name_c = CString::new(name).map_err(|_| "临时文件名非法".to_owned())?;
        match rustix::fs::openat(
            &parent_fd,
            name_c.as_c_str(),
            create_flags,
            Mode::from_raw_mode(0o644),
        ) {
            Ok(fd) => {
                created = Some((std::fs::File::from(fd), name_c));
                break;
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => {
                return Err(format!(
                    "创建临时文件失败（{:?}）",
                    std::io::Error::from(error).kind()
                ));
            }
        }
    }
    let Some((file, tmp_name)) = created else {
        return Err("无法分配临时文件".to_owned());
    };
    match finish_temp_file(file, &parent_fd, &tmp_name, &target_name, bytes) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = rustix::fs::unlinkat(&parent_fd, tmp_name.as_c_str(), AtFlags::empty());
            Err(error)
        }
    }
}

#[cfg(not(unix))]
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let (mut file, tmp) = create_temp_file(parent)?;
    let mut guard = TempFileGuard::new(tmp.clone());
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target became a symlink",
            ));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    rename_replace(&tmp, path)?;
    guard.disarm();
    Ok(())
}

#[cfg(not(unix))]
struct TempFileGuard {
    path: Option<PathBuf>,
}

#[cfg(not(unix))]
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

#[cfg(not(unix))]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(not(unix))]
fn create_temp_file(directory: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    for _ in 0..32 {
        let tmp = directory.join(temp_file_name());
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((file, tmp)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "unable to allocate temp file",
    ))
}

fn temp_file_name() -> String {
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
    name
}

#[cfg(not(unix))]
fn rename_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error)
            if cfg!(windows)
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) =>
        {
            let metadata = std::fs::symlink_metadata(to)?;
            if metadata.is_dir() {
                return Err(error);
            }
            std::fs::remove_file(to)?;
            std::fs::rename(from, to)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn validate_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        return validate_jpeg(bytes).then_some("jpeg");
    }
    if bytes.starts_with(PNG_SIGNATURE) {
        return validate_png(bytes).then_some("png");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return validate_webp(bytes).then_some("webp");
    }
    None
}

fn is_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
    )
}

fn validate_jpeg(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return false;
    }
    let mut pos = 2_usize;
    let mut saw_sof = false;
    let mut saw_sos = false;
    let mut saw_eoi = false;
    while pos < bytes.len() {
        if bytes[pos] != 0xFF {
            return false;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            return false;
        }
        let marker = bytes[pos];
        pos += 1;
        match marker {
            0xD9 => {
                saw_eoi = true;
                break;
            }
            0x00 | 0xD8 => return false,
            0x01 | 0xD0..=0xD7 => continue,
            _ => {}
        }
        if pos + 2 > bytes.len() {
            return false;
        }
        let length = usize::from(u16::from_be_bytes([bytes[pos], bytes[pos + 1]]));
        if length < 2 {
            return false;
        }
        let Some(segment_end) = pos.checked_add(length) else {
            return false;
        };
        if segment_end > bytes.len() {
            return false;
        }
        let payload = &bytes[pos + 2..segment_end];
        pos = segment_end;
        if is_sof_marker(marker) {
            if payload.len() < 6 {
                return false;
            }
            let height = usize::from(u16::from_be_bytes([payload[1], payload[2]]));
            let width = usize::from(u16::from_be_bytes([payload[3], payload[4]]));
            let components = usize::from(payload[5]);
            if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
                return false;
            }
            if components == 0 || payload.len() < 6 + 3 * components {
                return false;
            }
            saw_sof = true;
        } else if marker == 0xDA {
            if payload.is_empty() {
                return false;
            }
            let components = usize::from(payload[0]);
            if components == 0 || payload.len() != 1 + components * 2 + 3 {
                return false;
            }
            saw_sos = true;
            loop {
                if pos >= bytes.len() {
                    return false;
                }
                if bytes[pos] != 0xFF {
                    pos += 1;
                    continue;
                }
                if pos + 1 >= bytes.len() {
                    return false;
                }
                match bytes[pos + 1] {
                    0x00 => pos += 2,
                    0xFF => pos += 1,
                    0xD0..=0xD7 => pos += 2,
                    0xD9 => {
                        pos += 2;
                        saw_eoi = true;
                        break;
                    }
                    _ => break,
                }
            }
            if saw_eoi {
                break;
            }
        }
    }
    if !saw_eoi || !saw_sof || !saw_sos {
        return false;
    }
    bytes[pos..].iter().all(u8::is_ascii_whitespace)
}

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

const fn crc32_table() -> [u32; 256] {
    let mut table = [0_u32; 256];
    let mut index = 0_usize;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            if value & 1 == 1 {
                value = (value >> 1) ^ 0xEDB8_8320;
            } else {
                value >>= 1;
            }
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = crc32_table();

fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        let index = usize::try_from((crc ^ u32::from(byte)) & 0xFF).unwrap_or(0);
        crc = CRC32_TABLE[index] ^ (crc >> 8);
    }
    !crc
}

fn validate_png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return false;
    }
    let mut pos = 8_usize;
    let mut saw_ihdr = false;
    let mut saw_iend = false;
    while pos < bytes.len() {
        if pos + 12 > bytes.len() {
            return false;
        }
        let length =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(length) else {
            return false;
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            return false;
        };
        if crc_end > bytes.len() {
            return false;
        }
        let expected_crc = u32::from_be_bytes([
            bytes[data_end],
            bytes[data_end + 1],
            bytes[data_end + 2],
            bytes[data_end + 3],
        ]);
        if png_crc32(&bytes[pos + 4..data_end]) != expected_crc {
            return false;
        }
        let payload = &bytes[data_start..data_end];
        if !saw_ihdr {
            if chunk_type != b"IHDR" || length != 13 {
                return false;
            }
            let width =
                u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
            let height =
                u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
            if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
                return false;
            }
            let bit_depth = payload[8];
            let color_type = payload[9];
            if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
                return false;
            }
            if !matches!(color_type, 0 | 2 | 3 | 4 | 6) {
                return false;
            }
            if payload[10] != 0 || payload[11] != 0 || payload[12] > 1 {
                return false;
            }
            saw_ihdr = true;
        } else if chunk_type == b"IHDR" {
            return false;
        }
        if chunk_type == b"IEND" {
            if length != 0 || crc_end != bytes.len() {
                return false;
            }
            saw_iend = true;
            pos = crc_end;
            break;
        }
        pos = crc_end;
    }
    saw_ihdr && saw_iend && pos == bytes.len()
}

fn validate_vp8_payload(payload: &[u8]) -> bool {
    if payload.len() < 10 {
        return false;
    }
    if payload[0] & 1 != 0 || payload[3..6] != [0x9D, 0x01, 0x2A] {
        return false;
    }
    let width = usize::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF);
    let height = usize::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF);
    width > 0 && height > 0 && width <= 16_384 && height <= 16_384
}

fn validate_vp8l_payload(payload: &[u8]) -> bool {
    if payload.len() < 5 || payload[0] != 0x2F {
        return false;
    }
    let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
    let width = usize::try_from(bits & 0x3FFF).unwrap_or(0) + 1;
    let height = usize::try_from((bits >> 14) & 0x3FFF).unwrap_or(0) + 1;
    let version = (bits >> 29) & 0x07;
    version == 0 && width > 0 && height > 0 && width <= 16_384 && height <= 16_384
}

fn validate_vp8x_payload(payload: &[u8]) -> bool {
    if payload.len() != 10 || payload[1..4] != [0, 0, 0] {
        return false;
    }
    let width = 1
        + usize::from(payload[4])
        + (usize::from(payload[5]) << 8)
        + (usize::from(payload[6]) << 16);
    let height = 1
        + usize::from(payload[7])
        + (usize::from(payload[8]) << 8)
        + (usize::from(payload[9]) << 16);
    width > 0 && height > 0 && width <= 16_384 && height <= 16_384
}

fn validate_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if riff_size.checked_add(8) != Some(bytes.len()) {
        return false;
    }
    let mut pos = 12_usize;
    let mut chunks = 0_usize;
    while pos < bytes.len() {
        if pos + 8 > bytes.len() {
            return false;
        }
        let fourcc = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(size) else {
            return false;
        };
        if data_end > bytes.len() {
            return false;
        }
        let Some(padded_end) = data_end.checked_add(size & 1) else {
            return false;
        };
        if padded_end > bytes.len() {
            return false;
        }
        let payload = &bytes[data_start..data_end];
        let valid = match fourcc {
            b"VP8 " => validate_vp8_payload(payload),
            b"VP8L" => validate_vp8l_payload(payload),
            b"VP8X" => validate_vp8x_payload(payload),
            _ => false,
        };
        if !valid {
            return false;
        }
        chunks += 1;
        pos = padded_end;
    }
    chunks > 0 && pos == bytes.len()
}

/// 按与独立刮削一致的安全规则推导剧集根目录：`Season XX` / `SXX` / `Specials`
/// 的父目录严格位于根目录之内时取上一级，否则取视频父目录；直接位于根目录下
/// 的视频不产生剧集级目录（绝不向根目录写剧集级文件）。
pub(crate) fn derive_show_dir(root_path: &Path, target: &Path) -> Option<PathBuf> {
    let parent = target.parent()?;
    if parent == root_path || !parent.starts_with(root_path) {
        return None;
    }
    if is_season_directory(parent) {
        match parent.parent() {
            Some(grand) if grand != root_path && grand.starts_with(root_path) => {
                Some(grand.to_path_buf())
            }
            _ => Some(parent.to_path_buf()),
        }
    } else {
        Some(parent.to_path_buf())
    }
}

fn is_season_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(season_dir_number)
        .is_some()
}

fn season_dir_number(name: &str) -> Option<i64> {
    let lower = name.trim().to_ascii_lowercase();
    if lower == "specials" {
        return Some(0);
    }
    if let Some(rest) = lower.strip_prefix("season") {
        let rest = rest.trim();
        if !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()) {
            return rest.parse::<i64>().ok();
        }
    }
    if let Some(rest) = lower.strip_prefix('s') {
        if !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()) {
            return rest.parse::<i64>().ok();
        }
    }
    None
}

fn path_to_slash(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            let sanitized: String = part
                .to_string_lossy()
                .chars()
                .map(|ch| if ch.is_control() { '\u{FFFD}' } else { ch })
                .collect();
            parts.push(sanitized);
        }
    }
    parts.join("/")
}

fn display_name_or(name: &str, fallback: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().filter(|ch| !ch.is_control()).collect()
    }
}

fn sanitize_error(raw: &str) -> String {
    let redacted = omni_clients::redact_secrets_in_text(raw);
    let mut output = String::new();
    let mut count = 0_usize;
    for ch in redacted.chars() {
        if count >= MAX_ERROR_CHARS {
            break;
        }
        if ch.is_control() {
            continue;
        }
        output.push(ch);
        count += 1;
    }
    if output.is_empty() {
        "未知错误".to_owned()
    } else {
        output
    }
}

fn build_report(
    dry_run: bool,
    root: &AllowedRoot,
    target_path: String,
    truncated: bool,
    items: Vec<ScrapeItemReport>,
    artwork_written_count: usize,
) -> ScrapeReport {
    let mut items = items;
    items.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let scraped = items.iter().filter(|item| item.status == "scraped").count();
    let skipped = items.iter().filter(|item| item.status == "skipped").count();
    let failed = items.iter().filter(|item| item.status == "failed").count();
    let nfo_written_count = items
        .iter()
        .map(|item| usize::from(item.nfo_written) + usize::from(item.tvshow_nfo_written))
        .sum();
    ScrapeReport {
        dry_run,
        root_id: root.root_id,
        target_path,
        total_scanned: items.len(),
        scraped,
        skipped,
        failed,
        nfo_written_count,
        artwork_written_count,
        rescanned: false,
        truncated,
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::{derive_show_dir, season_dir_number, validate_image};

    const VALID_JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01,
        0x01, 0x11, 0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0x12, 0x34,
        0xFF, 0x00, 0x56, 0xFF, 0xD9,
    ];
    const VALID_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60,
        0x60, 0x60, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0xF6, 0x17, 0x38, 0x55, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    const VALID_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x12, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4C, 0x05, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn image_validator_accepts_minimal_valid_containers() {
        assert_eq!(validate_image(VALID_JPEG), Some("jpeg"));
        assert_eq!(validate_image(VALID_PNG), Some("png"));
        assert_eq!(validate_image(VALID_WEBP), Some("webp"));
        let mut jpeg_ws = VALID_JPEG.to_vec();
        jpeg_ws.extend_from_slice(b" \r\n\t");
        assert_eq!(validate_image(&jpeg_ws), Some("jpeg"));
    }

    #[test]
    fn image_validator_rejects_polyglots_truncation_and_trailing_payloads() {
        assert_eq!(validate_image(b"<html><body>nope</body></html>"), None);
        assert_eq!(validate_image(b"GIF89a"), None);
        assert_eq!(validate_image(b""), None);
        assert_eq!(
            validate_image(b"\xFF\xD8\xFF<html><script>alert(1)</script>"),
            None
        );

        for len in [0, 1, 2, 3, 4, 10, VALID_JPEG.len() - 1] {
            assert_eq!(validate_image(&VALID_JPEG[..len]), None, "jpeg len {len}");
        }
        for len in [0, 8, 20, VALID_PNG.len() - 1] {
            assert_eq!(validate_image(&VALID_PNG[..len]), None, "png len {len}");
        }
        for len in [0, 12, 16, VALID_WEBP.len() - 1] {
            assert_eq!(validate_image(&VALID_WEBP[..len]), None, "webp len {len}");
        }

        for valid in [VALID_JPEG, VALID_PNG, VALID_WEBP] {
            let mut trailing = valid.to_vec();
            trailing.extend_from_slice(b"<html><script>alert(1)</script>");
            assert_eq!(validate_image(&trailing), None);
        }

        let mut bad_png_crc = VALID_PNG.to_vec();
        bad_png_crc[29] ^= 0xFF;
        assert_eq!(validate_image(&bad_png_crc), None);
        let mut bad_png_len = VALID_PNG.to_vec();
        bad_png_len[11] = 0x7F;
        assert_eq!(validate_image(&bad_png_len), None);
        let mut bad_png_tail = VALID_PNG.to_vec();
        bad_png_tail.push(b' ');
        assert_eq!(validate_image(&bad_png_tail), None);

        let mut bad_webp_size = VALID_WEBP.to_vec();
        bad_webp_size[4] = 0x13;
        assert_eq!(validate_image(&bad_webp_size), None);
        let mut bad_webp_chunk = VALID_WEBP.to_vec();
        bad_webp_chunk[12..16].copy_from_slice(b"JUNK");
        assert_eq!(validate_image(&bad_webp_chunk), None);
        let mut bad_webp_tail = VALID_WEBP.to_vec();
        bad_webp_tail.push(0);
        assert_eq!(validate_image(&bad_webp_tail), None);
    }

    #[cfg(unix)]
    #[test]
    fn unix_fd_relative_write_rejects_symlink_chain_and_target() {
        use std::os::unix::fs::symlink;

        use super::write_file_sync;

        let base = std::env::temp_dir().join(format!(
            "omnipilot-scrape-write-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("ok")).expect("root creates");
        std::fs::create_dir_all(&outside).expect("outside creates");

        let target = root.join("ok/poster.jpg");
        write_file_sync(&root, &target, b"first").expect("write succeeds");
        write_file_sync(&root, &target, b"second").expect("replace succeeds");
        assert_eq!(std::fs::read(&target).expect("target reads"), b"second");

        symlink(&outside, root.join("link")).expect("parent symlink creates");
        let error = write_file_sync(&root, &root.join("link/poster.jpg"), b"evil")
            .expect_err("symlink parent rejected");
        assert!(
            error.contains("符号链接") || error.contains("不是目录"),
            "unexpected error: {error}"
        );
        assert!(!outside.join("poster.jpg").exists());

        let secret = outside.join("secret.txt");
        std::fs::write(&secret, b"keep").expect("secret writes");
        let linked_target = root.join("ok/linked.jpg");
        symlink(&secret, &linked_target).expect("target symlink creates");
        let error = write_file_sync(&root, &linked_target, b"overwrite")
            .expect_err("symlink target rejected");
        assert!(error.contains("符号链接"), "unexpected error: {error}");
        assert_eq!(std::fs::read(&secret).expect("secret reads"), b"keep");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn season_directory_names_are_case_insensitive_and_bounded() {
        assert_eq!(season_dir_number("Season 01"), Some(1));
        assert_eq!(season_dir_number("season 2"), Some(2));
        assert_eq!(season_dir_number("S03"), Some(3));
        assert_eq!(season_dir_number("s4"), Some(4));
        assert_eq!(season_dir_number("Specials"), Some(0));
        assert_eq!(season_dir_number("SPECIALS"), Some(0));
        assert_eq!(season_dir_number("Season"), None);
        assert_eq!(season_dir_number("Extras"), None);
        assert_eq!(season_dir_number("S01E01"), None);
    }

    #[test]
    fn show_dir_derivation_matches_season_layout_and_never_returns_root() {
        use std::path::Path;

        let root = Path::new("/media/tv");
        for target in [
            "/media/tv/Breaking Bad (2008)/Season 01/S01E01.mkv",
            "/media/tv/Breaking Bad (2008)/season 2/S01E01.mkv",
            "/media/tv/Breaking Bad (2008)/S03/S01E01.mkv",
            "/media/tv/Breaking Bad (2008)/Specials/S01E01.mkv",
            "/media/tv/Breaking Bad (2008)/S01E01.mkv",
        ] {
            assert_eq!(
                derive_show_dir(root, Path::new(target)),
                Some(Path::new("/media/tv/Breaking Bad (2008)").to_path_buf()),
                "{target}"
            );
        }
        // 季目录直接位于根目录下时回退到季目录本身（与 scrape 既有行为一致）。
        assert_eq!(
            derive_show_dir(root, Path::new("/media/tv/Season 01/S01E01.mkv")),
            Some(Path::new("/media/tv/Season 01").to_path_buf())
        );
        // 直接位于根目录下的视频绝不产生剧集级目录。
        assert_eq!(
            derive_show_dir(root, Path::new("/media/tv/S01E01.mkv")),
            None
        );
        // 越出根目录的路径不产生剧集级目录。
        assert_eq!(
            derive_show_dir(root, Path::new("/media/other/Show/Season 01/S01E01.mkv")),
            None
        );
    }
}
