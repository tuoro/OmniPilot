//! 独立原地影视刮削服务。
//!
//! 与「整理转移 / Watcher」解耦：不移动、不重命名任何视频文件，只在已配置且
//! 启用的媒体库根目录（电影 / 剧集）或监控目录目标目录内生成 NFO、海报与背景图。
//! 所有路径都经过词法校验、根目录 containment 与逐段符号链接校验；写文件采用
//! 同目录 `create_new` 临时文件 + `sync_all` + 原子 `rename`，绝不跟随符号链接
//! 覆盖根目录之外的文件。

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use omni_clients::{HttpClient, MediaInfo, MediaScraper, ProviderKind};
use omni_core::MediaType;
use omni_meta::{CustomWordRules, MetaInfo, recognize_path};
use omni_storage::{LibraryRepo, LibraryRoot, LibraryRootKind, StorageError, WatchDirectoryRepo};
use serde::{Deserialize, Serialize};

use crate::nfo;

/// 默认单次刮削处理的视频文件上限。
pub const DEFAULT_SCRAPE_LIMIT: usize = 200;
/// 单次刮削处理的视频文件硬上限。
pub const MAX_SCRAPE_LIMIT: usize = 500;
/// 目录遍历最大深度。
pub const MAX_SCRAPE_DEPTH: usize = 16;
/// 单次刮削任务的最大并发单元数。
pub const MAX_SCRAPE_CONCURRENCY: usize = 4;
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
    /// 单次最多处理的视频文件数（1..=500）。
    pub limit: usize,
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
        }
    }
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
    /// 本次扫描并处理的视频文件总数。
    pub total_scanned: usize,
    /// 状态为 `scraped` 的条目数。
    pub scraped: usize,
    /// 状态为 `skipped` 的条目数。
    pub skipped: usize,
    /// 状态为 `failed` 的条目数。
    pub failed: usize,
    /// 实际写入的 NFO 数量（含 `tvshow.nfo`）。
    pub nfo_written_count: usize,
    /// 实际写入的图片数量（海报 + 背景图）。
    pub artwork_written_count: usize,
    /// 是否触发了 Emby 增量扫描。
    pub rescanned: bool,
    /// 是否触达 `limit` 上限而截断。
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
        }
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

    /// 原地刮削指定路径（必须在已配置且启用的影视媒体库根目录或监控目标目录内）。
    ///
    /// # Errors
    ///
    /// - [`ScrapeError::InvalidInput`]：路径不合法、选项非法或 `tmdb_id` 作用范围不唯一；
    /// - [`ScrapeError::Forbidden`]：越出允许根目录或路径链包含符号链接；
    /// - [`ScrapeError::NotFound`]：目标路径不存在；
    /// - [`ScrapeError::Storage`]：读取根目录配置失败。
    pub async fn scrape_path(
        &self,
        path: &str,
        options: ScrapeOptions,
    ) -> Result<ScrapeReport, ScrapeError> {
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
    /// 音乐 / 有声书库返回 [`ScrapeError::InvalidInput`]，扫描失败返回
    /// [`ScrapeError::Emby`]。
    pub async fn scrape_library_root(
        &self,
        root_id: i64,
        options: ScrapeOptions,
        rescan_after: bool,
    ) -> Result<ScrapeReport, ScrapeError> {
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
            && (report.nfo_written_count > 0 || report.artwork_written_count > 0)
        {
            omni_emby::scan_library_root(&self.library, &root).await?;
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
        let limit = options.limit;
        let (paths, truncated) = tokio::task::spawn_blocking(move || {
            collect_video_candidates(&target, &root_path, limit)
        })
        .await
        .map_err(|error| ScrapeError::Internal(format!("扫描任务失败: {error}")))??;

        let mut candidates = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(candidate) = build_candidate(&path, &resolved, &options)? {
                candidates.push(candidate);
            }
        }
        validate_tmdb_scope(&options, &candidates)?;

        let units = build_units(candidates);
        let root = &resolved.root;
        let option_ref = &options;
        let batches: Vec<Vec<ScrapeItemReport>> = futures_util::stream::iter(units)
            .map(|unit| async move { self.process_unit(root, unit, option_ref).await })
            .buffer_unordered(MAX_SCRAPE_CONCURRENCY)
            .collect()
            .await;
        let items: Vec<ScrapeItemReport> = batches.into_iter().flatten().collect();
        Ok(build_report(
            options.dry_run,
            root,
            resolved.target_path,
            truncated,
            items,
        ))
    }

    async fn process_unit(
        &self,
        root: &AllowedRoot,
        unit: WorkUnit,
        options: &ScrapeOptions,
    ) -> Vec<ScrapeItemReport> {
        match unit {
            WorkUnit::Movie(candidate) => {
                vec![self.process_movie(root, *candidate, options).await]
            }
            WorkUnit::Show {
                show_dir,
                show_meta,
                episodes,
            } => {
                self.process_show(root, show_dir, *show_meta, episodes, options)
                    .await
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

    async fn process_movie(
        &self,
        root: &AllowedRoot,
        candidate: Candidate,
        options: &ScrapeOptions,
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
        if let Some((raw, path)) = poster_plan {
            match self.download_artwork(&raw).await {
                Ok(bytes) => match self.write_file(&root.path, &path, &bytes).await {
                    Ok(()) => item.poster_written = true,
                    Err(error) => errors.push(format!("写入海报失败: {error}")),
                },
                Err(error) => errors.push(format!("海报下载失败: {error}")),
            }
        }
        if let Some((raw, path)) = fanart_plan {
            match self.download_artwork(&raw).await {
                Ok(bytes) => match self.write_file(&root.path, &path, &bytes).await {
                    Ok(()) => item.fanart_written = true,
                    Err(error) => errors.push(format!("写入背景图失败: {error}")),
                },
                Err(error) => errors.push(format!("背景图下载失败: {error}")),
            }
        }
        finish_item(&mut item, &errors, false);
        item
    }

    async fn process_show(
        &self,
        root: &AllowedRoot,
        show_dir: PathBuf,
        show_meta: MetaInfo,
        episodes: Vec<Candidate>,
        options: &ScrapeOptions,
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
        if let Err(error) = check_directory_target(&root.path, &show_dir) {
            show_errors.push(error);
        }
        let show_dir_safe = show_errors.is_empty();
        let tvshow_path = nfo::tvshow_nfo_path(&show_dir);
        let (poster_path, fanart_path) = nfo::artwork_paths(&show_dir);
        let mut write_tvshow = false;
        let mut tvshow_bytes: Option<Vec<u8>> = None;
        let mut poster_plan = None;
        let mut fanart_plan = None;
        if show_dir_safe {
            match check_output_target(&root.path, &tvshow_path) {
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
            poster_plan = plan_artwork(
                root,
                options,
                &poster_path,
                media_artwork_url(media.as_ref(), true),
                "海报",
                &mut show_errors,
            );
            fanart_plan = plan_artwork(
                root,
                options,
                &fanart_path,
                media_artwork_url(media.as_ref(), false),
                "背景图",
                &mut show_errors,
            );
        }

        let mut tvshow_written = false;
        let mut poster_written = false;
        let mut fanart_written = false;
        if !options.dry_run {
            if write_tvshow {
                if let Some(bytes) = tvshow_bytes.as_deref() {
                    match self.write_file(&root.path, &tvshow_path, bytes).await {
                        Ok(()) => tvshow_written = true,
                        Err(error) => show_errors.push(format!("写入 tvshow.nfo 失败: {error}")),
                    }
                }
            }
            if let Some((raw, path)) = poster_plan {
                match self.download_artwork(&raw).await {
                    Ok(bytes) => match self.write_file(&root.path, &path, &bytes).await {
                        Ok(()) => poster_written = true,
                        Err(error) => show_errors.push(format!("写入海报失败: {error}")),
                    },
                    Err(error) => show_errors.push(format!("海报下载失败: {error}")),
                }
            }
            if let Some((raw, path)) = fanart_plan {
                match self.download_artwork(&raw).await {
                    Ok(bytes) => match self.write_file(&root.path, &path, &bytes).await {
                        Ok(()) => fanart_written = true,
                        Err(error) => show_errors.push(format!("写入背景图失败: {error}")),
                    },
                    Err(error) => show_errors.push(format!("背景图下载失败: {error}")),
                }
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
        if sniff_image(&bytes).is_none() {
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
                    LibraryRootKind::Movies | LibraryRootKind::TvShows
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
        show_dir: PathBuf,
        show_meta: Box<MetaInfo>,
        episodes: Vec<Candidate>,
    },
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
        LibraryRootKind::Movies | LibraryRootKind::TvShows => Ok(()),
        LibraryRootKind::Music => Err(ScrapeError::InvalidInput {
            field: "kind",
            message: "音乐库请使用 /api/v1/music/* 接口；原地影视刮削仅支持电影库与剧集库"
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
    limit: usize,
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
    walk_video_dir(target, 0, limit, &mut output, &mut truncated);
    output.sort();
    Ok((output, truncated))
}

fn walk_video_dir(
    directory: &Path,
    depth: usize,
    limit: usize,
    output: &mut Vec<PathBuf>,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *truncated {
            return;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if depth < MAX_SCRAPE_DEPTH {
                walk_video_dir(&path, depth + 1, limit, output, truncated);
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !crate::transfer::is_media_file_name(&name) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        if output.len() >= limit {
            *truncated = true;
            return;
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
    let show_dir = match parent {
        Some(parent) => {
            if is_season_directory(&parent) {
                match parent.parent() {
                    Some(grand) if grand != root_path && grand.starts_with(root_path) => {
                        grand.to_path_buf()
                    }
                    _ => parent,
                }
            } else {
                parent
            }
        }
        None => root_path.clone(),
    };
    if show_dir != *root_path && !show_dir.starts_with(root_path) {
        return Err(ScrapeError::Forbidden(
            "剧集目录越出允许根目录，已拒绝".to_owned(),
        ));
    }
    let show_relative = show_dir
        .strip_prefix(root_path)
        .map(path_to_slash)
        .unwrap_or_default();
    let mut show_meta = if show_relative.is_empty() {
        video_meta.clone()
    } else {
        recognize_path(&show_relative, &CustomWordRules::empty())
    };
    show_meta.media_type = MediaType::Tv;
    Ok(Some(Candidate {
        path: path.to_path_buf(),
        relative_path,
        meta: video_meta,
        media_type,
        season,
        episode,
        show_dir: Some(show_dir),
        show_meta: Some(show_meta),
    }))
}

fn infer_media_type(options: &ScrapeOptions, root: &AllowedRoot, meta: &MetaInfo) -> MediaType {
    if let Some(media_type) = options.media_type {
        return media_type;
    }
    if let Some(kind) = root.root_kind {
        return match kind {
            LibraryRootKind::Movies => MediaType::Movie,
            LibraryRootKind::TvShows => MediaType::Tv,
            _ => MediaType::Unknown,
        };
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

fn build_units(candidates: Vec<Candidate>) -> Vec<WorkUnit> {
    let mut units = Vec::new();
    let mut shows: BTreeMap<PathBuf, (MetaInfo, Vec<Candidate>)> = BTreeMap::new();
    for candidate in candidates {
        if candidate.media_type == MediaType::Movie {
            units.push(WorkUnit::Movie(Box::new(candidate)));
            continue;
        }
        let show_dir = candidate.show_dir.clone().unwrap_or_else(|| {
            candidate
                .path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        });
        let show_meta = candidate
            .show_meta
            .clone()
            .unwrap_or_else(|| candidate.meta.clone());
        let entry = shows
            .entry(show_dir)
            .or_insert_with(|| (show_meta, Vec::new()));
        entry.1.push(candidate);
    }
    for (show_dir, (show_meta, mut episodes)) in shows {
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

fn media_artwork_url(media: Option<&MediaInfo>, poster: bool) -> Option<String> {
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

fn check_output_target(root_path: &Path, target: &Path) -> Result<bool, String> {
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

fn write_file_sync(root_path: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    let _ = check_output_target(root_path, target)?;
    write_atomic(target, bytes).map_err(|error| format!("{:?}", error.kind()))
}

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

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn create_temp_file(directory: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    for _ in 0..32 {
        let tmp = temp_path(directory);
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

fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpeg");
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("png");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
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
    let artwork_written_count = items
        .iter()
        .map(|item| usize::from(item.poster_written) + usize::from(item.fanart_written))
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
    use super::{season_dir_number, sniff_image};

    #[test]
    fn image_magic_sniff_accepts_only_jpeg_png_webp() {
        assert_eq!(sniff_image(b"\xFF\xD8\xFF\xE0jpeg"), Some("jpeg"));
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1A\nrest"), Some("png"));
        assert_eq!(sniff_image(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some("webp"));
        assert_eq!(sniff_image(b"<html><body>nope</body></html>"), None);
        assert_eq!(sniff_image(b"GIF89a"), None);
        assert_eq!(sniff_image(b""), None);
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
}
