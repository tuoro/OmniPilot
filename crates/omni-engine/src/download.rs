//! 下载服务：打通「搜 → 刮 → 下 → 追踪」P0 闭环。
//!
//! 安全边界：
//! - 普通用户提交 HTTP(S) 种子链接必须携带同源站点，且站点必须处于启用状态；
//!   未携带站点的裸 HTTP(S) 抓取仅允许超级管理员，且固定走 `external_get`：
//!   仅公网地址、DNS pinning、禁止重定向/代理、4 MiB 上限与 20 秒总预算；
//! - `.torrent` 与站点凭据的拉取复用共享 [`HttpClient`] 的同源重定向与 4 MiB
//!   流式上限；
//! - 实时进度聚合按下载器并发、超时隔离，普通用户只能看到自己提交的任务。

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use omni_clients::{
    AddTorrentRequest, ClientError, DownloaderAddOutcome, DownloaderDriver, DownloaderTaskUpdate,
    HttpClient, SiteHttpRequest, SiteRateLimits, TorrentRef, TorrentSource, normalize_info_hash,
    parse_magnet_infohashes_checked, parse_torrent, resolve_site_url, validate_external_url,
};
use omni_core::{Event, EventBus, MediaType};
use omni_storage::{
    DownloadStatus, DownloadTaskPatch, DownloadTaskRecord, DownloadTaskRepo, DownloaderKind,
    DownloaderRecord, DownloaderRepo, NewDownloadTask, SiteRecord, SiteRepo, StorageError, User,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::search::{TorrentCache, TorrentCacheItem};

/// 实时进度聚合最多查询的活跃下载器数量。
pub const MAX_LIVE_DOWNLOADERS: usize = 64;
/// 实时进度列表最多合并的种子条目数量。
pub const MAX_LIVE_ITEMS: usize = 10_000;
/// 合并任务元信息时最多读取的任务行数（与实时列表上限对齐，避免 5000 条后丢失归属）。
const MAX_TASK_MERGE_ROWS: u32 = MAX_LIVE_ITEMS as u32;
/// 单任务限速上限：qB 5.3.2 将 `i32::MAX`（2_147_483_647）视为不限速（存成 0），最大有效值为 `i32::MAX - 1`。
const MAX_TASK_SPEED_LIMIT: u64 = i32::MAX as u64 - 1;
/// 单任务做种时间上限（qB WebAPI `toInt()` 的 i32 上界）。
const MAX_TASK_SEEDING_LIMIT: u64 = i32::MAX as u64;

/// 下载服务错误。
#[derive(Debug, Error)]
pub enum DownloadError {
    /// 请求字段不合法（映射为 422）。
    #[error("invalid download request: {message}")]
    InvalidInput {
        /// 出错字段。
        field: &'static str,
        /// 安全说明。
        message: String,
    },
    /// 权限不足（映射为 403）。
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// 资源不存在（映射为 404）。
    #[error("not found: {0}")]
    NotFound(String),
    /// 状态冲突（映射为 409）。
    #[error("conflict: {0}")]
    Conflict(&'static str, String),
    /// 上游下载器/种子源失败（映射为 502）。
    #[error("upstream error: {0}")]
    Upstream(&'static str, String),
    /// 存储层错误（映射为 500）。
    #[error(transparent)]
    Storage(#[from] StorageError),
}

impl DownloadError {
    /// 稳定的机器可读错误码。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "invalid_request",
            Self::Forbidden(_) => "forbidden",
            Self::NotFound(_) => "not_found",
            Self::Conflict(code, _) => code,
            Self::Upstream(code, _) => code,
            Self::Storage(_) => "internal_error",
        }
    }

    /// 面向用户的安全错误消息（不含任何凭据）。
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::InvalidInput { message, .. }
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Conflict(_, message)
            | Self::Upstream(_, message) => message.clone(),
            Self::Storage(_) => "存储操作失败".to_owned(),
        }
    }

    /// 是否应映射为 422。
    #[must_use]
    pub const fn is_invalid(&self) -> bool {
        matches!(self, Self::InvalidInput { .. })
    }
}

/// 提交下载输入。
#[derive(Debug, Clone, Default)]
pub struct SubmitDownloadInput {
    /// 磁力链或 HTTP(S) `.torrent` 链接。
    pub enclosure: Option<String>,
    /// 已缓存种子的摘要键（与 `enclosure` 二选一）。
    pub torrent_cache_hash: Option<String>,
    /// 站点 ID（HTTP 链接同源校验与凭据来源）。
    pub site_id: Option<i64>,
    /// 指定下载器；缺省使用全局默认启用下载器。
    pub downloader_id: Option<i64>,
    /// 媒体类型（缺省沿用缓存项或 `unknown`）。
    pub media_type: Option<MediaType>,
    /// 媒体数据源（`tmdb` / `douban`）。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 季号。
    pub season: Option<i64>,
    /// 集号文本。
    pub episodes: Option<String>,
    /// 标题（缺省从种子元信息推导）。
    pub title: Option<String>,
    /// 保存路径（缺省使用下载器默认路径）。
    pub save_path: Option<String>,
    /// 分类（缺省使用下载器默认分类）。
    pub category: Option<String>,
    /// 标签（缺省使用下载器默认标签）。
    pub tags: Option<Vec<String>>,
    /// 是否暂停添加。
    pub paused: bool,
    /// 分享率上限。
    pub ratio_limit: Option<f64>,
    /// 做种时间上限（分钟）。
    pub seeding_time_limit: Option<u64>,
    /// 下载限速（字节/秒，0 不限速）。
    pub download_limit: Option<u64>,
    /// 上传限速（字节/秒，0 不限速）。
    pub upload_limit: Option<u64>,
}

/// 提交下载结果（任务详情 + 是否重复）。
#[derive(Debug, Clone, Serialize)]
pub struct DownloadSubmission {
    /// 持久化任务记录（含 `info_hash`）。
    #[serde(flatten)]
    pub task: DownloadTaskRecord,
    /// 下载器返回重复种子（幂等成功）。
    pub duplicate: bool,
}

/// 实时下载列表中的离线/失败下载器提示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloaderWarning {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 下载器名称。
    pub downloader_name: String,
    /// 机器可读错误码。
    pub code: String,
    /// 安全提示文本。
    pub message: String,
}

/// 实时下载条目（下载器进度 + 持久化任务元信息）。
#[derive(Debug, Clone, Serialize)]
pub struct LiveDownload {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 下载器名称。
    pub downloader_name: String,
    /// 规范 info hash。
    pub info_hash: String,
    /// 合并后的标题。
    pub title: String,
    /// 归一化状态。
    pub status: DownloadStatus,
    /// 进度 0..=1。
    pub progress: f64,
    /// 下载速度。
    pub download_speed: u64,
    /// 上传速度。
    pub upload_speed: u64,
    /// 预计剩余秒数。
    pub eta: Option<u64>,
    /// 总大小。
    pub size_bytes: u64,
    /// 已下载字节。
    pub downloaded_bytes: u64,
    /// 保存路径。
    pub save_path: String,
    /// 分类。
    pub category: Option<String>,
    /// 标签。
    pub tags: Vec<String>,
    /// 分享率。
    pub ratio: f64,
    /// 分享率是否为“无限”。
    pub ratio_infinite: bool,
    /// 做种者数量。
    pub seeds: Option<u32>,
    /// 下载者数量。
    pub peers: Option<u32>,
    /// 添加时间。
    pub added_on: Option<i64>,
    /// 完成时间。
    pub completion_on: Option<i64>,
    /// 安全错误摘要。
    pub error: Option<String>,
    /// 下载限速。
    pub download_limit: Option<u64>,
    /// 上传限速。
    pub upload_limit: Option<u64>,
    /// 下载方向是否被下载器显式停传（Transmission `downloadLimited=true` 且
    /// `downloadLimit=0` 表示禁止该方向传输，与不限速不同）。
    #[serde(default)]
    pub download_limit_blocked: bool,
    /// 上传方向是否被下载器显式停传（Transmission `uploadLimited=true` 且
    /// `uploadLimit=0` 表示禁止该方向传输，与不限速不同）。
    #[serde(default)]
    pub upload_limit_blocked: bool,
    /// 持久化任务 ID（下载器存在但任务表无记录时为 `None`）。
    pub task_id: Option<i64>,
    /// 提交用户 ID（超级管理员视角可能为 `None`）。
    pub user_id: Option<i64>,
    /// 站点 ID。
    pub site_id: Option<i64>,
    /// 站点名称。
    pub site_name: Option<String>,
    /// 媒体类型。
    pub media_type: MediaType,
    /// 媒体数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 季号。
    pub season: Option<i64>,
    /// 集号文本。
    pub episodes: Option<String>,
}

/// 实时下载查询。
#[derive(Debug, Clone, Default)]
pub struct LiveDownloadQuery {
    /// 仅查询指定下载器。
    pub downloader_id: Option<i64>,
    /// 仅返回指定状态。
    pub status: Option<DownloadStatus>,
    /// 1-based 页码。
    pub page: u32,
    /// 每页条数。
    pub page_size: u32,
    /// 用户显式重试被拒绝的登录（默认 false，自动轮询绝不清除凭据拒绝标记）。
    pub retry_auth: bool,
}

/// 实时下载分页结果（附离线下载器警告）。
#[derive(Debug, Clone, Serialize)]
pub struct DownloadListResult {
    /// 当前页条目。
    pub items: Vec<LiveDownload>,
    /// 过滤后总数。
    pub total: u64,
    /// 当前页码。
    pub page: u32,
    /// 每页条数。
    pub page_size: u32,
    /// 离线/失败下载器提示。
    pub warnings: Vec<DownloaderWarning>,
}

/// 更新下载任务输入。
#[derive(Debug, Clone, Default)]
pub struct UpdateDownloadInput {
    /// 下载限速（`Some(0)` 不限速）。
    pub download_limit: Option<u64>,
    /// 上传限速（`Some(0)` 不限速）。
    pub upload_limit: Option<u64>,
    /// 分类（仅 qBittorrent）。
    pub category: Option<String>,
    /// 标签。
    pub tags: Option<Vec<String>>,
    /// 保存路径。
    pub save_path: Option<String>,
    /// 分享率上限。
    pub ratio_limit: Option<f64>,
    /// 做种时间上限（分钟）。
    pub seeding_time_limit: Option<u64>,
}

/// 下载器连通性测试结果。
#[derive(Debug, Clone, Serialize)]
pub struct DownloaderTestResult {
    /// 是否成功。
    pub ok: bool,
    /// 下载器类型。
    pub kind: DownloaderKind,
    /// 远端版本号（失败时为 `None`）。
    pub version: Option<String>,
    /// 耗时毫秒。
    pub elapsed_ms: u64,
    /// 安全提示文本。
    pub message: String,
}

fn push_hash_candidate(candidates: &mut Vec<String>, hash: &str) {
    if !candidates.iter().any(|existing| existing == hash) {
        candidates.push(hash.to_owned());
    }
}

fn expand_hash_candidate(candidates: &mut Vec<String>, hash: &str) {
    push_hash_candidate(candidates, hash);
    if hash.len() == 64 {
        push_hash_candidate(candidates, &hash[..40]);
    }
}

fn remote_attests_hash(outcome: &DownloaderAddOutcome, hash: &str) -> bool {
    let matches_v1 = outcome.info_hash_v1.as_deref().is_some_and(|v1| v1 == hash);
    let matches_v2 = outcome.info_hash_v2.as_deref().is_some_and(|v2| {
        v2 == hash || (hash.len() == 40 && v2.len() == 64 && v2.starts_with(hash))
    });
    matches_v1 || matches_v2
}

fn trusted_same_torrent_migration(
    previous_hash: &str,
    canonical_hash: &str,
    outcome: &DownloaderAddOutcome,
) -> bool {
    previous_hash != canonical_hash
        && remote_attests_hash(outcome, previous_hash)
        && remote_attests_hash(outcome, canonical_hash)
        && (outcome.has_metadata || hashes_same_side(previous_hash, canonical_hash))
}

struct ResolvedSource {
    source: TorrentSource,
    info_hash: String,
    candidate_hashes: Vec<String>,
    /// 仅来自本地 Bencode `.torrent` 解析出的双向哈希（同一 `info` 字典的 SHA-1/SHA-256），
    /// 磁力链始终为空，避免未验证的磁力链 `xt` 参数被写入 `alternate_hash`。
    trusted_bencode_hashes: Vec<String>,
    title_hint: Option<String>,
    size_bytes: u64,
    site_id: Option<i64>,
    site_name: Option<String>,
    cache: Option<TorrentCacheItem>,
}

/// 下载服务。
#[derive(Clone)]
pub struct DownloadService {
    http: HttpClient,
    downloaders: DownloaderRepo,
    tasks: DownloadTaskRepo,
    sites: SiteRepo,
    torrents: TorrentCache,
    events: EventBus,
}

impl fmt::Debug for DownloadService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadService")
            .field("torrents_len", &self.torrents.len())
            .finish_non_exhaustive()
    }
}

impl DownloadService {
    /// 构造下载服务。
    #[must_use]
    pub fn new(
        http: HttpClient,
        downloaders: DownloaderRepo,
        tasks: DownloadTaskRepo,
        sites: SiteRepo,
        torrents: TorrentCache,
        events: EventBus,
    ) -> Self {
        Self {
            http,
            downloaders,
            tasks,
            sites,
            torrents,
            events,
        }
    }

    /// 提交下载：解析/计算 info hash、安全拉取 `.torrent`、推送下载器并原子 upsert。
    ///
    /// 这是用户主动操作：会先清除目标下载器的凭据拒绝标记，允许重新登录一次。
    pub async fn submit_download(
        &self,
        actor: &User,
        input: SubmitDownloadInput,
    ) -> Result<DownloadSubmission, DownloadError> {
        self.submit_download_inner(actor, input, true).await
    }

    /// 后台（订阅等）提交下载：绝不清除凭据拒绝标记。
    pub(crate) async fn submit_download_background(
        &self,
        actor: &User,
        input: SubmitDownloadInput,
    ) -> Result<DownloadSubmission, DownloadError> {
        self.submit_download_inner(actor, input, false).await
    }

    async fn submit_download_inner(
        &self,
        actor: &User,
        input: SubmitDownloadInput,
        retry_auth: bool,
    ) -> Result<DownloadSubmission, DownloadError> {
        let enclosure = input.enclosure.as_deref().map(str::trim).unwrap_or("");
        let cache_hash = input
            .torrent_cache_hash
            .as_deref()
            .map(str::trim)
            .unwrap_or("");
        if enclosure.is_empty() == cache_hash.is_empty() {
            return Err(DownloadError::InvalidInput {
                field: "enclosure",
                message: "必须且只能提供 enclosure 或 torrent_cache 之一".to_owned(),
            });
        }
        validate_task_limits(
            input.download_limit,
            input.upload_limit,
            input.seeding_time_limit,
        )?;
        let downloader = self.resolve_downloader(input.downloader_id).await?;
        if downloader.kind == DownloaderKind::Transmission && input.seeding_time_limit.is_some() {
            return Err(DownloadError::InvalidInput {
                field: "seeding_time_limit",
                message: "Transmission 不支持设置做种时长上限".to_owned(),
            });
        }
        let resolved = if !cache_hash.is_empty() {
            self.resolve_cached_source(actor, cache_hash, input.site_id)
                .await?
        } else {
            self.resolve_enclosure_source(actor, enclosure, input.site_id)
                .await?
        };
        let ResolvedSource {
            source,
            info_hash,
            candidate_hashes,
            trusted_bencode_hashes,
            title_hint,
            size_bytes,
            site_id,
            site_name,
            cache,
        } = resolved;

        let mut existing = None;
        for candidate in &candidate_hashes {
            if let Some(record) = self
                .tasks
                .get_by_key_or_alias(downloader.id, candidate)
                .await
                .map_err(DownloadError::Storage)?
            {
                if !actor.is_superuser && record.user_id != actor.id {
                    return Err(DownloadError::Conflict(
                        "download_task_exists",
                        "该下载任务已被其他用户提交".to_owned(),
                    ));
                }
                if existing.is_none() {
                    existing = Some(record);
                }
            }
        }

        let media_type = input
            .media_type
            .or_else(|| cache.as_ref().and_then(|item| item.media_type))
            .unwrap_or(MediaType::Unknown);
        let (mut media_source, mut media_id) = (
            normalize_opt(input.media_source.as_deref()),
            normalize_opt(input.media_id.as_deref()),
        );
        if media_source.is_none() && media_id.is_none() {
            if let Some(cache) = cache.as_ref() {
                media_source = normalize_opt(cache.media_source.as_deref());
                media_id = normalize_opt(cache.media_id.as_deref());
            }
        }
        if media_source.is_some() != media_id.is_some() {
            return Err(DownloadError::InvalidInput {
                field: "media_source",
                message: "media_source 与 media_id 必须同时提供".to_owned(),
            });
        }
        if let Some(source_name) = media_source.as_deref() {
            if !matches!(source_name, "tmdb" | "douban") {
                return Err(DownloadError::InvalidInput {
                    field: "media_source",
                    message: "media_source 仅支持 tmdb 或 douban".to_owned(),
                });
            }
        }
        if let Some(media_id) = media_id.as_deref() {
            if media_id.len() > 128 || media_id.chars().any(char::is_control) {
                return Err(DownloadError::InvalidInput {
                    field: "media_id",
                    message: "media_id 长度须为 1 至 128 且不含控制字符".to_owned(),
                });
            }
        }
        if let Some(season) = input.season {
            if !(0..=10_000).contains(&season) {
                return Err(DownloadError::InvalidInput {
                    field: "season",
                    message: "season 必须在 0 至 10000 之间".to_owned(),
                });
            }
        }
        if let Some(episodes) = input.episodes.as_deref() {
            if episodes.len() > 256 || episodes.chars().any(char::is_control) {
                return Err(DownloadError::InvalidInput {
                    field: "episodes",
                    message: "episodes 长度不能超过 256 且不能包含控制字符".to_owned(),
                });
            }
        }
        let title = finalize_title(
            input.title.as_deref(),
            title_hint.as_deref(),
            cache.as_ref().and_then(|item| item.title.as_deref()),
            &info_hash,
        );
        let site_name =
            site_name.or_else(|| cache.as_ref().and_then(|item| item.site_name.clone()));
        let save_path = non_empty(input.save_path.as_deref())
            .or_else(|| non_empty(downloader.default_save_path.as_deref()));
        let category = non_empty(input.category.as_deref())
            .or_else(|| non_empty(downloader.default_category.as_deref()));
        let tags = match input.tags.clone() {
            Some(tags) => validate_task_tags(tags)?,
            None => validate_task_tags(normalize_legacy_default_tags(&downloader.default_tags))?,
        };
        let paused = input.paused;

        // 必须在全部输入校验通过之后、真正调用下载器之前清除凭据拒绝标记，
        // 避免无效请求（如 media_source/media_id 未配对）提前清标记引发后台重登。
        if retry_auth && actor.is_superuser {
            self.http
                .downloader_controls()
                .state(&downloader)
                .clear_credentials_rejected();
        }
        let driver = DownloaderDriver::from_record(self.http.clone(), &downloader)
            .map_err(|error| map_client_error(&error, "downloader_unavailable", "下载器"))?;
        let add_request = AddTorrentRequest {
            source: Some(source),
            save_path: save_path.clone(),
            category: category.clone(),
            tags: tags.clone(),
            paused,
            ratio_limit: input.ratio_limit,
            seeding_time_limit: input.seeding_time_limit,
            download_limit: input.download_limit,
            upload_limit: input.upload_limit,
        };
        let outcome = driver
            .add_torrent(&add_request)
            .await
            .map_err(|error| map_client_error(&error, "downloader_error", "下载器"))?;

        let canonical_hash = outcome
            .info_hash
            .clone()
            .unwrap_or_else(|| info_hash.clone());
        let canonical_existing = self
            .tasks
            .get_by_key_or_alias(downloader.id, &canonical_hash)
            .await
            .map_err(DownloadError::Storage)?;
        let canonical_existing = if canonical_existing.is_none() {
            if let Some(previous) = existing
                .as_ref()
                .filter(|record| record.info_hash != canonical_hash)
            {
                if trusted_same_torrent_migration(&previous.info_hash, &canonical_hash, &outcome) {
                    if !actor.is_superuser && previous.user_id != actor.id {
                        return Err(DownloadError::Conflict(
                            "download_task_exists",
                            "该下载任务已被其他用户提交".to_owned(),
                        ));
                    }
                    let migrated = self
                        .tasks
                        .migrate_info_hash(
                            downloader.id,
                            &previous.info_hash,
                            &canonical_hash,
                            previous.user_id,
                            previous.id,
                        )
                        .await
                        .map_err(|error| match error {
                            StorageError::Conflict(_) => DownloadError::Conflict(
                                "download_task_exists",
                                "该下载任务已被其他用户提交".to_owned(),
                            ),
                            other => DownloadError::Storage(other),
                        })?;
                    let Some(migrated) = migrated else {
                        return Err(DownloadError::NotFound("下载任务不存在".to_owned()));
                    };
                    Some(migrated)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            canonical_existing
        };
        if !actor.is_superuser {
            if let Some(record) = canonical_existing.as_ref() {
                if record.user_id != actor.id {
                    return Err(DownloadError::Conflict(
                        "download_task_exists",
                        "该下载任务已被其他用户提交".to_owned(),
                    ));
                }
            }
            if outcome.duplicate && canonical_existing.is_none() {
                return Err(DownloadError::Conflict(
                    "torrent_already_exists",
                    "下载器中已存在该种子，无法认领".to_owned(),
                ));
            }
        }
        let alternate_hash = alternate_hash_for(&canonical_hash, &outcome, &trusted_bencode_hashes);
        let new_task = NewDownloadTask {
            downloader_id: downloader.id,
            user_id: actor.id,
            info_hash: canonical_hash,
            alternate_hash,
            title,
            site_id,
            site_name,
            media_type,
            media_source,
            media_id,
            season: input.season,
            episodes: normalize_opt(input.episodes.as_deref()),
            save_path,
            category,
            tags,
            size_bytes: i64::try_from(size_bytes).unwrap_or(i64::MAX),
            status: if paused {
                DownloadStatus::Paused
            } else {
                DownloadStatus::Queued
            },
        };
        let record = self
            .tasks
            .upsert_owned(&new_task, actor.is_superuser)
            .await
            .map_err(|error| match error {
                StorageError::Conflict(_) => DownloadError::Conflict(
                    "download_task_exists",
                    "该下载任务已被其他用户提交".to_owned(),
                ),
                other => DownloadError::Storage(other),
            })?;
        let _ = self.events.publish(Event::download_added(
            record.downloader_id,
            record.info_hash.clone(),
            record.user_id,
            record.title.clone(),
            outcome.duplicate,
        ));
        Ok(DownloadSubmission {
            task: record,
            duplicate: outcome.duplicate,
        })
    }

    async fn resolve_downloader(
        &self,
        downloader_id: Option<i64>,
    ) -> Result<DownloaderRecord, DownloadError> {
        let record = if let Some(id) = downloader_id {
            self.downloaders
                .get_by_id(id)
                .await
                .map_err(DownloadError::Storage)?
        } else {
            self.downloaders
                .get_default_active()
                .await
                .map_err(DownloadError::Storage)?
        };
        let Some(record) = record else {
            return Err(if downloader_id.is_some() {
                DownloadError::NotFound("下载器不存在".to_owned())
            } else {
                DownloadError::Conflict("no_default_downloader", "未配置默认下载器".to_owned())
            });
        };
        if !record.is_active {
            return Err(DownloadError::Conflict(
                "downloader_unavailable",
                "下载器未启用".to_owned(),
            ));
        }
        Ok(record)
    }

    async fn load_site(
        &self,
        actor: &User,
        site_id: Option<i64>,
    ) -> Result<Option<SiteRecord>, DownloadError> {
        let Some(site_id) = site_id else {
            return Ok(None);
        };
        let site = self
            .sites
            .get_by_id(site_id)
            .await
            .map_err(DownloadError::Storage)?;
        let Some(site) = site else {
            return Err(DownloadError::NotFound("站点不存在".to_owned()));
        };
        if !actor.is_superuser && !site.is_active {
            return Err(DownloadError::Forbidden("站点未启用".to_owned()));
        }
        Ok(Some(site))
    }

    async fn resolve_cached_source(
        &self,
        actor: &User,
        cache_hash: &str,
        requested_site_id: Option<i64>,
    ) -> Result<ResolvedSource, DownloadError> {
        if cache_hash.len() > 128 || !cache_hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(DownloadError::NotFound("种子缓存不存在或已过期".to_owned()));
        }
        let item = self
            .torrents
            .get_by_hash(cache_hash)
            .ok_or_else(|| DownloadError::NotFound("种子缓存不存在或已过期".to_owned()))?;
        let enclosure = item
            .enclosure
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| DownloadError::InvalidInput {
                field: "torrent_cache",
                message: "缓存项缺少种子链接".to_owned(),
            })?
            .to_owned();
        let site = if let Some(site_id) = requested_site_id {
            let site = self.load_site(actor, Some(site_id)).await?;
            if let Some(site) = site.as_ref() {
                if !site.domain.eq_ignore_ascii_case(item.domain.trim()) {
                    return Err(DownloadError::InvalidInput {
                        field: "site_id",
                        message: "site_id 与缓存项所属站点不匹配".to_owned(),
                    });
                }
            }
            site
        } else {
            let site = self
                .sites
                .get_by_domain(&item.domain)
                .await
                .map_err(DownloadError::Storage)?;
            if let Some(site) = site.as_ref() {
                if !actor.is_superuser && !site.is_active {
                    return Err(DownloadError::Forbidden("站点未启用".to_owned()));
                }
            }
            site
        };
        self.resolve_enclosure_with_cache(actor, &enclosure, site, Some(item))
            .await
    }

    async fn resolve_enclosure_source(
        &self,
        actor: &User,
        enclosure: &str,
        site_id: Option<i64>,
    ) -> Result<ResolvedSource, DownloadError> {
        let site = self.load_site(actor, site_id).await?;
        self.resolve_enclosure_with_cache(actor, enclosure, site, None)
            .await
    }

    async fn resolve_enclosure_with_cache(
        &self,
        actor: &User,
        enclosure: &str,
        site: Option<SiteRecord>,
        cache: Option<TorrentCacheItem>,
    ) -> Result<ResolvedSource, DownloadError> {
        if enclosure.chars().any(char::is_control) || enclosure.len() > 8192 {
            return Err(DownloadError::InvalidInput {
                field: "enclosure",
                message: "enclosure 长度不能超过 8192 且不能包含控制字符".to_owned(),
            });
        }
        let site_id = site.as_ref().map(|record| record.id);
        let site_name = site.as_ref().map(|record| record.name.clone());
        let lower = enclosure.to_ascii_lowercase();
        if lower.starts_with("magnet:") {
            let magnet_hashes = parse_magnet_infohashes_checked(enclosure).map_err(|message| {
                DownloadError::InvalidInput {
                    field: "enclosure",
                    message,
                }
            })?;
            let info_hash =
                magnet_hashes
                    .first()
                    .cloned()
                    .ok_or_else(|| DownloadError::InvalidInput {
                        field: "enclosure",
                        message: "磁力链缺少合法的 btih/btmh info hash".to_owned(),
                    })?;
            let mut candidate_hashes = Vec::new();
            for hash in &magnet_hashes {
                expand_hash_candidate(&mut candidate_hashes, hash);
            }
            let title_hint = magnet_display_name(enclosure);
            return Ok(ResolvedSource {
                source: TorrentSource::Link(enclosure.to_owned()),
                info_hash,
                candidate_hashes,
                trusted_bencode_hashes: Vec::new(),
                title_hint,
                size_bytes: cache.as_ref().and_then(|item| item.size).unwrap_or(0),
                site_id,
                site_name,
                cache,
            });
        }
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let url = Url::parse(enclosure).map_err(|_| DownloadError::InvalidInput {
                field: "enclosure",
                message: "种子链接不是合法 URL".to_owned(),
            })?;
            if url.username() != "" || url.password().is_some() || url.host_str().is_none() {
                return Err(DownloadError::InvalidInput {
                    field: "enclosure",
                    message: "种子链接不能包含用户信息".to_owned(),
                });
            }
            if site.is_none() && !actor.is_superuser {
                return Err(DownloadError::Forbidden(
                    "普通用户提交 HTTP 种子链接必须指定站点".to_owned(),
                ));
            }
            let bytes = self.fetch_torrent_bytes(actor, site.as_ref(), &url).await?;
            let meta = parse_torrent(&bytes).map_err(|_| DownloadError::InvalidInput {
                field: "enclosure",
                message: "种子文件不是合法的 Bencode torrent".to_owned(),
            })?;
            let filename = format!(
                "{}.torrent",
                &meta.info_hash[..12.min(meta.info_hash.len())]
            );
            let mut candidate_hashes = Vec::new();
            let mut trusted_bencode_hashes = Vec::new();
            expand_hash_candidate(&mut candidate_hashes, &meta.info_hash);
            push_hash_candidate(&mut trusted_bencode_hashes, &meta.info_hash);
            if let Some(v2) = meta.info_hash_v2.as_deref() {
                expand_hash_candidate(&mut candidate_hashes, v2);
                push_hash_candidate(&mut trusted_bencode_hashes, v2);
            }
            return Ok(ResolvedSource {
                source: TorrentSource::Torrent { bytes, filename },
                info_hash: meta.info_hash,
                candidate_hashes,
                trusted_bencode_hashes,
                title_hint: Some(meta.name),
                size_bytes: meta.size_bytes,
                site_id,
                site_name,
                cache,
            });
        }
        Err(DownloadError::InvalidInput {
            field: "enclosure",
            message: "仅支持 magnet: 或 http(s) 种子链接".to_owned(),
        })
    }

    async fn fetch_torrent_bytes(
        &self,
        actor: &User,
        site: Option<&SiteRecord>,
        url: &Url,
    ) -> Result<Vec<u8>, DownloadError> {
        if let Some(site) = site {
            if !actor.is_superuser && !site.is_active {
                return Err(DownloadError::Forbidden("站点未启用".to_owned()));
            }
            let base = Url::parse(&site.url).map_err(|_| {
                DownloadError::Upstream("torrent_fetch_failed", "站点地址不合法".to_owned())
            })?;
            let resolved = resolve_site_url(&base, url.as_str())
                .ok_or_else(|| DownloadError::Forbidden("种子链接与站点不同源".to_owned()))?;
            let timeout = Duration::from_secs(site.timeout.clamp(1, 120).unsigned_abs());
            let limits = SiteRateLimits::from_site(site);
            let secrets: Vec<&str> = [
                site.rss.as_deref(),
                site.cookie.as_deref(),
                site.apikey.as_deref(),
                site.token.as_deref(),
                Some(url.as_str()),
            ]
            .into_iter()
            .flatten()
            .collect();
            let response = self
                .http
                .site_get(SiteHttpRequest {
                    site_id: site.id,
                    url: &resolved,
                    cookie: site.cookie.as_deref(),
                    user_agent: site.ua.as_deref(),
                    apikey: site.apikey.as_deref(),
                    token: site.token.as_deref(),
                    extra_headers: &[],
                    timeout,
                    limits,
                    secrets: &secrets,
                })
                .await
                .map_err(|error| map_torrent_fetch_error(&error))?;
            Ok(response.body)
        } else {
            if !actor.is_superuser {
                return Err(DownloadError::Forbidden(
                    "普通用户提交 HTTP 种子链接必须指定站点".to_owned(),
                ));
            }
            validate_external_url(url).map_err(|_| DownloadError::InvalidInput {
                field: "enclosure",
                message: "种子链接必须为不含用户信息与 fragment 的公网 http(s) 地址".to_owned(),
            })?;
            // 完整 URL 与全部非空查询参数值都纳入精确脱敏集合，避免错误响应回显
            // passkey / token 等凭据。
            let query_values: Vec<String> = url
                .query_pairs()
                .map(|(_, value)| value.into_owned())
                .filter(|value| !value.is_empty())
                .collect();
            let mut secrets: Vec<&str> = vec![url.as_str()];
            secrets.extend(query_values.iter().map(String::as_str));
            self.http
                .external_get(
                    "torrent",
                    url,
                    &[],
                    Duration::from_secs(20),
                    &secrets,
                    false,
                )
                .await
                .map_err(|error| map_torrent_fetch_error(&error))
        }
    }

    /// 并发聚合所有活跃下载器（或指定下载器）的实时进度。
    pub async fn list_live_downloads(
        &self,
        actor: &User,
        query: &LiveDownloadQuery,
    ) -> Result<DownloadListResult, DownloadError> {
        let downloaders: Vec<DownloaderRecord> = if let Some(id) = query.downloader_id {
            let record = self
                .downloaders
                .get_by_id(id)
                .await
                .map_err(DownloadError::Storage)?;
            match record {
                Some(record) if record.is_active => vec![record],
                _ => return Err(DownloadError::NotFound("下载器不存在或未启用".to_owned())),
            }
        } else {
            self.downloaders
                .list_active_limited(MAX_LIVE_DOWNLOADERS as u32)
                .await
                .map_err(DownloadError::Storage)?
        };
        if query.retry_auth {
            if !actor.is_superuser {
                return Err(DownloadError::Forbidden(
                    "仅管理员可重试下载器认证".to_owned(),
                ));
            }
            let controls = self.http.downloader_controls();
            for record in &downloaders {
                controls.state(record).clear_credentials_rejected();
            }
        }
        let scope = if actor.is_superuser {
            None
        } else {
            Some(actor.id)
        };
        let tasks = self
            .tasks
            .list_for_scope(scope, MAX_TASK_MERGE_ROWS)
            .await
            .map_err(DownloadError::Storage)?;
        let mut task_map: HashMap<(i64, String), DownloadTaskRecord> = HashMap::new();
        for task in tasks {
            task_map.insert((task.downloader_id, task.info_hash.clone()), task);
        }
        let mut futures = FuturesUnordered::new();
        for record in downloaders {
            let http = self.http.clone();
            futures.push(async move {
                let downloader_id = record.id;
                let downloader_name = record.name.clone();
                let timeout =
                    Duration::from_secs(record.timeout_secs.clamp(1, 300).unsigned_abs() + 2);
                match DownloaderDriver::from_record(http, &record) {
                    Ok(driver) => {
                        match tokio::time::timeout(timeout, driver.list_torrents()).await {
                            Ok(Ok(torrents)) => Ok((downloader_id, downloader_name, torrents)),
                            Ok(Err(error)) => Err((
                                downloader_id,
                                downloader_name,
                                client_error_code(&error),
                                client_error_message(&error),
                            )),
                            Err(_) => Err((
                                downloader_id,
                                downloader_name,
                                "timeout".to_owned(),
                                "下载器查询超时".to_owned(),
                            )),
                        }
                    }
                    Err(_) => Err((
                        downloader_id,
                        downloader_name,
                        "config_error".to_owned(),
                        "下载器配置无效".to_owned(),
                    )),
                }
            });
        }
        let mut warnings = Vec::new();
        let mut merged: Vec<LiveDownload> = Vec::new();
        let mut merge_truncated = false;
        while let Some(result) = futures.next().await {
            match result {
                Ok((downloader_id, downloader_name, mut torrents)) => {
                    if torrents.len() > MAX_LIVE_ITEMS {
                        torrents.truncate(MAX_LIVE_ITEMS);
                        warnings.push(DownloaderWarning {
                            downloader_id,
                            downloader_name: downloader_name.clone(),
                            code: "truncated".to_owned(),
                            message: format!(
                                "下载器「{downloader_name}」返回超过 {MAX_LIVE_ITEMS} 个种子，已截断至 {MAX_LIVE_ITEMS} 条"
                            ),
                        });
                    }
                    for torrent in torrents {
                        let mut task = task_map.get(&(downloader_id, torrent.info_hash.clone()));
                        // 仅当远端已加载真实元数据时才按跨侧 `infohash_v1`/`infohash_v2` 关联与迁移，
                        // 防止未验证元数据的伪造 hybrid 磁力链劫持或隐藏他人任务。
                        if task.is_none() && torrent.has_metadata {
                            if let Some(v1) = torrent.info_hash_v1.as_deref() {
                                task = task_map.get(&(downloader_id, v1.to_owned()));
                            }
                        }
                        if task.is_none() {
                            if let Some(v2) = torrent.info_hash_v2.as_deref() {
                                let allow_v2 = torrent.has_metadata
                                    || hashes_same_side(&torrent.info_hash, v2);
                                if allow_v2 {
                                    task = task_map.get(&(downloader_id, v2.to_owned()));
                                    if task.is_none() && v2.len() == 64 {
                                        if let Some(prefix) = v2.get(..40) {
                                            task =
                                                task_map.get(&(downloader_id, prefix.to_owned()));
                                        }
                                    }
                                }
                            }
                        }
                        let mut clear_task = false;
                        let mut migrated_record: Option<DownloadTaskRecord> = None;
                        if let Some(record) = task {
                            if record.info_hash != torrent.info_hash {
                                match self
                                    .tasks
                                    .migrate_info_hash(
                                        downloader_id,
                                        &record.info_hash,
                                        &torrent.info_hash,
                                        record.user_id,
                                        record.id,
                                    )
                                    .await
                                {
                                    Ok(Some(migrated)) => {
                                        migrated_record = Some(migrated);
                                    }
                                    Ok(None) => {
                                        tracing::warn!(
                                            downloader_id,
                                            old_hash = %record.info_hash,
                                            new_hash = %torrent.info_hash,
                                            "download task disappeared during live hash migration"
                                        );
                                        clear_task = true;
                                    }
                                    Err(StorageError::Conflict(_)) => {
                                        tracing::warn!(
                                            downloader_id,
                                            old_hash = %record.info_hash,
                                            new_hash = %torrent.info_hash,
                                            "download task hash migration conflict; hiding stale owner"
                                        );
                                        clear_task = true;
                                    }
                                    Err(error) => {
                                        tracing::warn!(
                                            downloader_id,
                                            old_hash = %record.info_hash,
                                            new_hash = %torrent.info_hash,
                                            error = %error,
                                            "download task hash migration failed"
                                        );
                                    }
                                }
                            }
                        }
                        if clear_task {
                            task = None;
                        } else if let Some(migrated) = migrated_record.as_ref() {
                            task = Some(migrated);
                        }
                        if let Some(record) = task {
                            // 仅在远端已加载真实元数据（`has_metadata`）时补齐另一侧 hash，
                            // 防止未校验元数据的伪造双 xt 磁力链抢占他人别名。
                            if torrent.has_metadata
                                && record.info_hash == torrent.info_hash
                                && record.alternate_hash.is_none()
                            {
                                if let Some(alternate) =
                                    alternate_for_torrent(&record.info_hash, &torrent)
                                {
                                    match self
                                        .tasks
                                        .fill_alternate_hash(
                                            downloader_id,
                                            &record.info_hash,
                                            record.user_id,
                                            record.id,
                                            &alternate,
                                        )
                                        .await
                                    {
                                        Ok(true) => {}
                                        Ok(false) => {
                                            tracing::debug!(
                                                downloader_id,
                                                task_id = record.id,
                                                "download task alternate hash skipped (already set or occupied)"
                                            );
                                        }
                                        Err(error) => {
                                            tracing::warn!(
                                                downloader_id,
                                                error = %error,
                                                "download task alternate hash fill failed"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        if !actor.is_superuser
                            && !task.is_some_and(|record| record.user_id == actor.id)
                        {
                            continue;
                        }
                        if let Some(status) = query.status {
                            if torrent.status != status {
                                continue;
                            }
                        }
                        if merged.len() >= MAX_LIVE_ITEMS {
                            if !merge_truncated {
                                merge_truncated = true;
                                warnings.push(DownloaderWarning {
                                    downloader_id: 0,
                                    downloader_name: "全部下载器".to_owned(),
                                    code: "truncated".to_owned(),
                                    message: format!(
                                        "多个下载器合并的种子超过 {MAX_LIVE_ITEMS} 条，已截断至 {MAX_LIVE_ITEMS} 条"
                                    ),
                                });
                            }
                            break;
                        }
                        let (
                            title,
                            site_id,
                            site_name,
                            media_type,
                            media_source,
                            media_id,
                            season,
                            episodes,
                            task_id,
                            user_id,
                        ) = match task {
                            Some(record) => (
                                if record.title.is_empty() {
                                    torrent.name.clone()
                                } else {
                                    record.title.clone()
                                },
                                record.site_id,
                                record.site_name.clone(),
                                record.media_type,
                                record.media_source.clone(),
                                record.media_id.clone(),
                                record.season,
                                record.episodes.clone(),
                                Some(record.id),
                                Some(record.user_id),
                            ),
                            None => (
                                torrent.name.clone(),
                                None,
                                None,
                                MediaType::Unknown,
                                None,
                                None,
                                None,
                                None,
                                None,
                                None,
                            ),
                        };
                        merged.push(LiveDownload {
                            downloader_id,
                            downloader_name: downloader_name.clone(),
                            info_hash: torrent.info_hash.clone(),
                            title,
                            status: torrent.status,
                            progress: torrent.progress,
                            download_speed: torrent.download_speed,
                            upload_speed: torrent.upload_speed,
                            eta: torrent.eta,
                            size_bytes: torrent.size_bytes,
                            downloaded_bytes: torrent.downloaded_bytes,
                            save_path: torrent.save_path.clone(),
                            category: torrent.category.clone(),
                            tags: torrent.tags.clone(),
                            ratio: torrent.ratio,
                            ratio_infinite: torrent.ratio_infinite,
                            seeds: torrent.seeds,
                            peers: torrent.peers,
                            added_on: torrent.added_on,
                            completion_on: torrent.completion_on,
                            error: torrent.error.clone(),
                            download_limit: torrent.download_limit,
                            upload_limit: torrent.upload_limit,
                            download_limit_blocked: torrent.download_limit_blocked,
                            upload_limit_blocked: torrent.upload_limit_blocked,
                            task_id,
                            user_id,
                            site_id,
                            site_name,
                            media_type,
                            media_source,
                            media_id,
                            season,
                            episodes,
                        });
                    }
                }
                Err((downloader_id, downloader_name, code, message)) => {
                    warnings.push(DownloaderWarning {
                        downloader_id,
                        downloader_name,
                        code,
                        message,
                    });
                }
            }
        }
        warnings.sort_by_key(|warning| warning.downloader_id);
        merged.sort_by(|left, right| {
            left.downloader_id
                .cmp(&right.downloader_id)
                .then_with(|| left.info_hash.cmp(&right.info_hash))
        });
        let page = query.page.max(1);
        let page_size = query.page_size.clamp(1, 200);
        let total = merged.len() as u64;
        let start = (page as usize - 1).saturating_mul(page_size as usize);
        let items = merged
            .into_iter()
            .skip(start)
            .take(page_size as usize)
            .collect();
        Ok(DownloadListResult {
            items,
            total,
            page,
            page_size,
            warnings,
        })
    }

    async fn load_task_for_actor(
        &self,
        actor: &User,
        downloader_id: i64,
        info_hash: &str,
    ) -> Result<DownloadTaskRecord, DownloadError> {
        let task = self
            .tasks
            .get_by_key_or_alias(downloader_id, info_hash)
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载任务不存在".to_owned()))?;
        if !actor.is_superuser && task.user_id != actor.id {
            return Err(DownloadError::Forbidden("无权操作该下载任务".to_owned()));
        }
        Ok(task)
    }

    async fn active_downloader(
        &self,
        downloader_id: i64,
    ) -> Result<DownloaderRecord, DownloadError> {
        let record = self
            .downloaders
            .get_by_id(downloader_id)
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载器不存在".to_owned()))?;
        if !record.is_active {
            return Err(DownloadError::Conflict(
                "downloader_unavailable",
                "下载器未启用".to_owned(),
            ));
        }
        Ok(record)
    }

    fn driver(&self, record: &DownloaderRecord) -> Result<DownloaderDriver, DownloadError> {
        DownloaderDriver::from_record(self.http.clone(), record)
            .map_err(|error| map_client_error(&error, "downloader_unavailable", "下载器"))
    }

    /// 远端当前 TorrentID 与本地任务键不同时，原子迁移 DB 键（旧 hash 存入 alternate_hash）。
    async fn migrate_control_hash(
        &self,
        task: &DownloadTaskRecord,
        current_hash: String,
    ) -> Result<String, DownloadError> {
        if current_hash == task.info_hash {
            return Ok(current_hash);
        }
        let migrated = self
            .tasks
            .migrate_info_hash(
                task.downloader_id,
                &task.info_hash,
                &current_hash,
                task.user_id,
                task.id,
            )
            .await
            .map_err(|error| match error {
                StorageError::Conflict(_) => DownloadError::Conflict(
                    "download_task_exists",
                    "该下载任务已被其他用户提交".to_owned(),
                ),
                other => DownloadError::Storage(other),
            })?;
        migrated
            .map(|record| record.info_hash)
            .ok_or_else(|| DownloadError::NotFound("下载任务不存在".to_owned()))
    }

    /// 暂停任务。
    pub async fn pause_task(
        &self,
        actor: &User,
        downloader_id: i64,
        raw_hash: &str,
    ) -> Result<(), DownloadError> {
        let info_hash = require_hash(raw_hash)?;
        let task = self
            .load_task_for_actor(actor, downloader_id, &info_hash)
            .await?;
        let record = self.active_downloader(downloader_id).await?;
        if actor.is_superuser {
            self.http
                .downloader_controls()
                .state(&record)
                .clear_credentials_rejected();
        }
        let driver = self.driver(&record)?;
        let torrent_ref = TorrentRef::new(task.info_hash.clone(), task.alternate_hash.clone());
        let current_hash = driver
            .pause(&torrent_ref)
            .await
            .map_err(|error| map_control_error(&error, "暂停"))?;
        let _ = self.migrate_control_hash(&task, current_hash).await?;
        let updated = self
            .tasks
            .update_status_by_id(downloader_id, task.id, task.user_id, DownloadStatus::Paused)
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载任务不存在".to_owned()))?;
        let _ = self.events.publish(Event::download_updated(
            downloader_id,
            updated.info_hash,
            task.user_id,
            "paused",
        ));
        Ok(())
    }

    /// 恢复任务。
    pub async fn resume_task(
        &self,
        actor: &User,
        downloader_id: i64,
        raw_hash: &str,
    ) -> Result<(), DownloadError> {
        let info_hash = require_hash(raw_hash)?;
        let task = self
            .load_task_for_actor(actor, downloader_id, &info_hash)
            .await?;
        let record = self.active_downloader(downloader_id).await?;
        if actor.is_superuser {
            self.http
                .downloader_controls()
                .state(&record)
                .clear_credentials_rejected();
        }
        let driver = self.driver(&record)?;
        let torrent_ref = TorrentRef::new(task.info_hash.clone(), task.alternate_hash.clone());
        let current_hash = driver
            .resume(&torrent_ref)
            .await
            .map_err(|error| map_control_error(&error, "恢复"))?;
        let _ = self.migrate_control_hash(&task, current_hash).await?;
        let updated = self
            .tasks
            .update_status_by_id(downloader_id, task.id, task.user_id, DownloadStatus::Queued)
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载任务不存在".to_owned()))?;
        let _ = self.events.publish(Event::download_updated(
            downloader_id,
            updated.info_hash,
            task.user_id,
            "resumed",
        ));
        Ok(())
    }

    /// 更新任务限速/标签/分类/保存路径。
    pub async fn update_task(
        &self,
        actor: &User,
        downloader_id: i64,
        raw_hash: &str,
        input: UpdateDownloadInput,
    ) -> Result<DownloadTaskRecord, DownloadError> {
        let info_hash = require_hash(raw_hash)?;
        let task = self
            .load_task_for_actor(actor, downloader_id, &info_hash)
            .await?;
        validate_task_limits(
            input.download_limit,
            input.upload_limit,
            input.seeding_time_limit,
        )?;
        let tags = match input.tags.clone() {
            Some(tags) => Some(validate_task_tags(tags)?),
            None => None,
        };
        let record = self.active_downloader(downloader_id).await?;
        if record.kind == DownloaderKind::Transmission && input.seeding_time_limit.is_some() {
            return Err(DownloadError::InvalidInput {
                field: "seeding_time_limit",
                message: "Transmission 不支持设置做种时长上限".to_owned(),
            });
        }
        if actor.is_superuser {
            self.http
                .downloader_controls()
                .state(&record)
                .clear_credentials_rejected();
        }
        let driver = self.driver(&record)?;
        let update = DownloaderTaskUpdate {
            download_limit: input.download_limit,
            upload_limit: input.upload_limit,
            category: input.category.clone(),
            tags: tags.clone(),
            save_path: input.save_path.clone(),
            ratio_limit: input.ratio_limit,
            seeding_time_limit: input.seeding_time_limit,
        };
        let torrent_ref = TorrentRef::new(task.info_hash.clone(), task.alternate_hash.clone());
        let current_hash = driver
            .update(&torrent_ref, &update)
            .await
            .map_err(|error| map_control_error(&error, "更新"))?;
        let _ = self.migrate_control_hash(&task, current_hash).await?;
        let patch = DownloadTaskPatch {
            title: None,
            site_id: None,
            site_name: None,
            media_type: None,
            media_source: None,
            media_id: None,
            season: None,
            episodes: None,
            save_path: input.save_path.map(Some),
            category: input.category.map(Some),
            tags,
            size_bytes: None,
            status: None,
        };
        let updated = self
            .tasks
            .update_fields_by_id(downloader_id, task.id, task.user_id, &patch)
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载任务不存在".to_owned()))?;
        let _ = self.events.publish(Event::download_updated(
            downloader_id,
            updated.info_hash.clone(),
            task.user_id,
            "updated",
        ));
        Ok(updated)
    }

    /// 删除任务：调用下载器删除（不存在视为幂等），随后标记 `deleted`。
    pub async fn delete_task(
        &self,
        actor: &User,
        downloader_id: i64,
        raw_hash: &str,
        delete_files: bool,
    ) -> Result<(), DownloadError> {
        let info_hash = require_hash(raw_hash)?;
        let task = self
            .load_task_for_actor(actor, downloader_id, &info_hash)
            .await?;
        let record = self
            .downloaders
            .get_by_id(downloader_id)
            .await
            .map_err(DownloadError::Storage)?;
        if let Some(record) = record.as_ref().filter(|record| record.is_active) {
            if actor.is_superuser {
                self.http
                    .downloader_controls()
                    .state(record)
                    .clear_credentials_rejected();
            }
            let driver = self.driver(record)?;
            let torrent_ref = TorrentRef::new(task.info_hash.clone(), task.alternate_hash.clone());
            match driver.delete(&torrent_ref, delete_files).await {
                Ok(()) | Err(ClientError::NotFound(_)) => {}
                Err(error) => return Err(map_control_error(&error, "删除")),
            }
        }
        let deleted = self
            .tasks
            .update_status_by_id(
                downloader_id,
                task.id,
                task.user_id,
                DownloadStatus::Deleted,
            )
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载任务不存在".to_owned()))?;
        let _ = self.events.publish(Event::download_deleted(
            downloader_id,
            deleted.info_hash,
            task.user_id,
            delete_files,
        ));
        Ok(())
    }

    /// 测试下载器连通性（失败也返回结构化结果，不泄露上游错误详情）。
    pub async fn test_downloader(
        &self,
        downloader_id: i64,
    ) -> Result<DownloaderTestResult, DownloadError> {
        let record = self
            .downloaders
            .get_by_id(downloader_id)
            .await
            .map_err(DownloadError::Storage)?
            .ok_or_else(|| DownloadError::NotFound("下载器不存在".to_owned()))?;
        self.http
            .downloader_controls()
            .state(&record)
            .clear_credentials_rejected();
        let started = tokio::time::Instant::now();
        let result = match DownloaderDriver::from_record(self.http.clone(), &record) {
            Ok(driver) => match driver.test_connection().await {
                Ok(version) => DownloaderTestResult {
                    ok: true,
                    kind: record.kind,
                    version: Some(version),
                    elapsed_ms: elapsed_ms(started),
                    message: "连接成功".to_owned(),
                },
                Err(error) => DownloaderTestResult {
                    ok: false,
                    kind: record.kind,
                    version: None,
                    elapsed_ms: elapsed_ms(started),
                    message: client_error_message(&error),
                },
            },
            Err(_) => DownloaderTestResult {
                ok: false,
                kind: record.kind,
                version: None,
                elapsed_ms: elapsed_ms(started),
                message: "下载器配置无效".to_owned(),
            },
        };
        Ok(result)
    }
}

fn elapsed_ms(started: tokio::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn alternate_for_torrent(
    record_hash: &str,
    torrent: &omni_clients::DownloaderTorrent,
) -> Option<String> {
    let record_hash = normalize_info_hash(record_hash)?;
    let mut candidates: Vec<String> = Vec::new();
    if let Some(v1) = torrent
        .info_hash_v1
        .as_deref()
        .and_then(normalize_info_hash)
    {
        candidates.push(v1);
    }
    if let Some(v2) = torrent
        .info_hash_v2
        .as_deref()
        .and_then(normalize_info_hash)
    {
        candidates.push(v2);
    }
    if let Some(hash) = normalize_info_hash(&torrent.info_hash) {
        candidates.push(hash);
    }
    candidates
        .into_iter()
        .find(|hash| !hashes_same_side(&record_hash, hash))
}

fn hashes_same_side(left: &str, right: &str) -> bool {
    left == right
        || (left.len() == 40 && right.len() == 64 && right.starts_with(left))
        || (right.len() == 40 && left.len() == 64 && left.starts_with(right))
}

/// 仅从可信来源推导另一侧 hash：
/// 1. 远端下载器在**已加载真实元数据**（`outcome.has_metadata`）时同时返回 `infohash_v1` 与 `infohash_v2`；
/// 2. 本地解析 `.torrent` 文件从同一 `info` 字典算出的双向哈希（`trusted_bencode_hashes`）。
///
/// 绝不从用户提交的裸磁力链 `xt` 候选直接推导，防止跨用户伪造 `btmh` 越权操作或占坑。
fn alternate_hash_for(
    canonical: &str,
    outcome: &DownloaderAddOutcome,
    trusted_bencode_hashes: &[String],
) -> Option<String> {
    let canonical = normalize_info_hash(canonical)?;
    if outcome.has_metadata {
        let v1 = outcome
            .info_hash_v1
            .as_deref()
            .and_then(normalize_info_hash);
        let v2 = outcome
            .info_hash_v2
            .as_deref()
            .and_then(normalize_info_hash);
        if let (Some(v1), Some(v2)) = (v1.as_deref(), v2.as_deref()) {
            if hashes_same_side(&canonical, v1) {
                return Some(v2.to_owned());
            }
            if hashes_same_side(&canonical, v2) {
                return Some(v1.to_owned());
            }
        }
    }
    let mut others: Vec<String> = trusted_bencode_hashes
        .iter()
        .filter_map(|hash| normalize_info_hash(hash))
        .filter(|hash| !hashes_same_side(&canonical, hash))
        .collect();
    others.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
    others.dedup();
    others.into_iter().next()
}

/// 兼容旧版本数据库中可能存在的含逗号 `default_tags`：按 qB 历史行为拆分、去空、去重，
/// 同时裁剪超长或超过 64 个上限的旧条目，防止升级后阻断提交或订阅。
fn normalize_legacy_default_tags(tags: &[String]) -> Vec<String> {
    const MAX_TAGS: usize = 64;
    const MAX_TAG_CHARS: usize = 128;
    let mut normalized = Vec::with_capacity(tags.len().min(MAX_TAGS));
    let mut dropped = 0usize;
    for entry in tags {
        for part in entry.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.chars().count() > MAX_TAG_CHARS || trimmed.chars().any(char::is_control) {
                dropped += 1;
                continue;
            }
            if normalized.iter().any(|existing| existing == trimmed) {
                continue;
            }
            if normalized.len() >= MAX_TAGS {
                dropped += 1;
                continue;
            }
            normalized.push(trimmed.to_owned());
        }
    }
    if dropped > 0 {
        tracing::warn!(
            dropped,
            kept = normalized.len(),
            "legacy downloader default_tags contained invalid or excess entries after comma split"
        );
    }
    normalized
}

fn validate_task_limits(
    download_limit: Option<u64>,
    upload_limit: Option<u64>,
    seeding_time_limit: Option<u64>,
) -> Result<(), DownloadError> {
    for (value, field, max) in [
        (download_limit, "download_limit", MAX_TASK_SPEED_LIMIT),
        (upload_limit, "upload_limit", MAX_TASK_SPEED_LIMIT),
        (
            seeding_time_limit,
            "seeding_time_limit",
            MAX_TASK_SEEDING_LIMIT,
        ),
    ] {
        if value.is_some_and(|limit| limit > max) {
            return Err(DownloadError::InvalidInput {
                field,
                message: format!("{field} 不能超过 {max}"),
            });
        }
    }
    Ok(())
}

fn validate_task_tags(tags: Vec<String>) -> Result<Vec<String>, DownloadError> {
    const MAX_TAGS: usize = 64;
    const MAX_TAG_CHARS: usize = 128;
    if tags.len() > MAX_TAGS {
        return Err(DownloadError::InvalidInput {
            field: "tags",
            message: format!("tags 不能超过 {MAX_TAGS} 个"),
        });
    }
    let mut result = Vec::with_capacity(tags.len());
    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_TAG_CHARS {
            return Err(DownloadError::InvalidInput {
                field: "tags",
                message: format!("每个标签长度须为 1 至 {MAX_TAG_CHARS} 个字符"),
            });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(DownloadError::InvalidInput {
                field: "tags",
                message: "标签不能包含控制字符".to_owned(),
            });
        }
        if trimmed.contains(',') {
            return Err(DownloadError::InvalidInput {
                field: "tags",
                message: "标签不能包含逗号".to_owned(),
            });
        }
        if !result.iter().any(|existing: &String| existing == trimmed) {
            result.push(trimmed.to_owned());
        }
    }
    Ok(result)
}

fn require_hash(raw: &str) -> Result<String, DownloadError> {
    normalize_info_hash(raw).ok_or_else(|| DownloadError::InvalidInput {
        field: "hash",
        message: "info_hash 必须为 40 或 64 位十六进制".to_owned(),
    })
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn normalize_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.to_ascii_lowercase())
}

fn magnet_display_name(uri: &str) -> Option<String> {
    let url = Url::parse(uri).ok()?;
    url.query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("dn"))
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn finalize_title(
    input_title: Option<&str>,
    meta_title: Option<&str>,
    cache_title: Option<&str>,
    info_hash: &str,
) -> String {
    for candidate in [input_title, meta_title, cache_title] {
        if let Some(text) = non_empty(candidate) {
            let cleaned: String = text
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .take(512)
                .collect();
            let trimmed = cleaned.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    info_hash.to_owned()
}

fn map_torrent_fetch_error(error: &ClientError) -> DownloadError {
    match error {
        ClientError::ResponseTooLarge { .. } => DownloadError::InvalidInput {
            field: "enclosure",
            message: "种子文件超过 4 MiB 上限".to_owned(),
        },
        // 私网/回环/云元数据/非法地址等安全策略拒绝：清晰映射为 4xx，绝不伪装成 502。
        ClientError::Config(_) => DownloadError::InvalidInput {
            field: "enclosure",
            message: "种子链接必须为公网 http(s) 地址".to_owned(),
        },
        // 外部抓取禁止重定向；3xx 一律拒绝，不跟随 Location。
        ClientError::Status { status, .. } if (300..400).contains(status) => {
            DownloadError::Forbidden("种子链接不允许重定向".to_owned())
        }
        _ => DownloadError::Upstream("torrent_fetch_failed", "种子文件拉取失败".to_owned()),
    }
}

const LOGIN_REJECTED_HINT: &str =
    "登录被拒绝：账号密码错误、输错次数太多被暂时封禁，或下载器不允许从这个地址访问";

fn map_client_error(error: &ClientError, code: &'static str, label: &str) -> DownloadError {
    let message = match error {
        ClientError::Timeout(_) => format!("{label}请求超时"),
        ClientError::CircuitOpen(_) => format!("{label}熔断中"),
        ClientError::Status { status, .. } => format!("{label}返回 HTTP {status}"),
        ClientError::NotFound(_) => format!("{label}中不存在该资源"),
        ClientError::AuthRejected(_) => format!("{label}{LOGIN_REJECTED_HINT}"),
        _ => format!("{label}请求失败"),
    };
    DownloadError::Upstream(code, message)
}

fn map_control_error(error: &ClientError, action: &str) -> DownloadError {
    match error {
        ClientError::NotFound(_) => {
            DownloadError::NotFound(format!("下载器中不存在该种子，无法{action}"))
        }
        _ => map_client_error(error, "downloader_error", "下载器"),
    }
}

fn client_error_code(error: &ClientError) -> String {
    match error {
        ClientError::Timeout(_) => "timeout",
        ClientError::CircuitOpen(_) => "circuit_open",
        ClientError::Status { .. } => "downloader_error",
        ClientError::NotFound(_) => "not_found",
        ClientError::AuthRejected(_) => "login_rejected",
        ClientError::Busy(_) => "busy",
        ClientError::ResponseTooLarge { .. } => "response_too_large",
        ClientError::SnapshotLimit { .. } => "snapshot_too_large",
        _ => "downloader_error",
    }
    .to_owned()
}

fn client_error_message(error: &ClientError) -> String {
    match error {
        ClientError::Timeout(_) => "下载器请求超时".to_owned(),
        ClientError::CircuitOpen(_) => "下载器熔断中".to_owned(),
        ClientError::Status { status, .. } => format!("下载器返回 HTTP {status}"),
        ClientError::NotFound(_) => "下载器中不存在该资源".to_owned(),
        ClientError::AuthRejected(_) => format!("下载器{LOGIN_REJECTED_HINT}"),
        ClientError::Busy(_) => "下载器繁忙".to_owned(),
        ClientError::ResponseTooLarge { .. } => "下载器响应体超过大小上限".to_owned(),
        ClientError::SnapshotLimit { .. } => "下载器快照超过安全上限".to_owned(),
        _ => "下载器请求失败".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DownloadError, MAX_LIVE_ITEMS, MAX_TASK_MERGE_ROWS, MAX_TASK_SEEDING_LIMIT,
        MAX_TASK_SPEED_LIMIT, alternate_hash_for, client_error_code, client_error_message,
        map_client_error, map_torrent_fetch_error, validate_task_limits, validate_task_tags,
    };
    use omni_clients::{ClientError, DownloaderAddOutcome};

    #[test]
    fn torrent_fetch_error_maps_security_rejections_to_4xx_and_never_leaks() {
        let private =
            ClientError::Config("external url resolves to a non-public address".to_owned());
        let mapped = map_torrent_fetch_error(&private);
        assert!(matches!(mapped, DownloadError::InvalidInput { .. }));
        assert!(!matches!(mapped, DownloadError::Upstream(..)));
        assert!(!format!("{mapped:?}").contains("non-public"));

        let redirect = ClientError::Status {
            status: 302,
            message: "Location: http://example.com/?passkey=LEAK".to_owned(),
        };
        let mapped = map_torrent_fetch_error(&redirect);
        assert!(matches!(mapped, DownloadError::Forbidden(_)));
        assert_eq!(mapped.code(), "forbidden");
        assert!(!format!("{mapped:?}").contains("LEAK"));

        let too_large = ClientError::ResponseTooLarge {
            limit: 4 * 1024 * 1024,
        };
        let mapped = map_torrent_fetch_error(&too_large);
        assert!(matches!(mapped, DownloadError::InvalidInput { .. }));
        assert!(mapped.to_string().contains("4 MiB"));

        let upstream = ClientError::Status {
            status: 500,
            message: "body with passkey=LEAK".to_owned(),
        };
        let mapped = map_torrent_fetch_error(&upstream);
        assert!(matches!(
            mapped,
            DownloadError::Upstream("torrent_fetch_failed", _)
        ));
        assert_eq!(mapped.message(), "种子文件拉取失败");
        assert_eq!(mapped.code(), "torrent_fetch_failed");
        assert!(!format!("{mapped:?}").contains("LEAK"));
    }

    #[test]
    fn task_merge_rows_aligns_with_live_item_limit() {
        assert_eq!(MAX_TASK_MERGE_ROWS as usize, MAX_LIVE_ITEMS);
        assert_eq!(MAX_LIVE_ITEMS, 10_000);
    }

    #[test]
    fn task_limit_and_tag_validation_rejects_without_clamping() {
        assert!(validate_task_limits(Some(MAX_TASK_SPEED_LIMIT), Some(0), None).is_ok());
        assert!(matches!(
            validate_task_limits(Some(MAX_TASK_SPEED_LIMIT + 1), None, None),
            Err(DownloadError::InvalidInput {
                field: "download_limit",
                ..
            })
        ));
        assert!(matches!(
            validate_task_limits(None, Some(MAX_TASK_SPEED_LIMIT + 1), None),
            Err(DownloadError::InvalidInput {
                field: "upload_limit",
                ..
            })
        ));
        assert!(validate_task_limits(None, None, Some(MAX_TASK_SEEDING_LIMIT)).is_ok());
        assert!(matches!(
            validate_task_limits(None, None, Some(MAX_TASK_SEEDING_LIMIT + 1)),
            Err(DownloadError::InvalidInput {
                field: "seeding_time_limit",
                ..
            })
        ));
        assert!(validate_task_tags(vec!["a,b".to_owned()]).is_err());
        assert!(validate_task_tags(vec!["bad\u{0007}".to_owned()]).is_err());
        assert_eq!(
            validate_task_tags(vec![" hd ".to_owned(), "hd".to_owned()]).expect("dedup"),
            vec!["hd".to_owned()]
        );
    }

    #[test]
    fn alternate_hash_picks_the_other_hash_side() {
        let v1 = "11".repeat(20);
        let v2 = "22".repeat(32);
        let prefix = v2[..40].to_owned();
        let hybrid = DownloaderAddOutcome {
            info_hash: Some(v1.clone()),
            duplicate: false,
            name: None,
            info_hash_v1: Some(v1.clone()),
            info_hash_v2: Some(v2.clone()),
            has_metadata: true,
        };
        assert_eq!(alternate_hash_for(&v1, &hybrid, &[]), Some(v2.clone()));
        assert_eq!(alternate_hash_for(&prefix, &hybrid, &[]), Some(v1.clone()));
        // 未加载元数据时，远端仅回显磁力链双 xt 不可写入 alternate_hash。
        let unverified_magnet = DownloaderAddOutcome {
            has_metadata: false,
            ..hybrid.clone()
        };
        assert_eq!(alternate_hash_for(&v1, &unverified_magnet, &[]), None);
        let v2_only = DownloaderAddOutcome {
            info_hash: Some(v2.clone()),
            duplicate: false,
            name: None,
            info_hash_v1: None,
            info_hash_v2: Some(v2.clone()),
            has_metadata: true,
        };
        assert_eq!(
            alternate_hash_for(&v2, &v2_only, &[v2.clone(), prefix]),
            None
        );
        // 来自 .torrent bencode 的双向哈希在远端未返回字段时也可信。
        let bencode_only = DownloaderAddOutcome {
            info_hash: Some(v1.clone()),
            duplicate: false,
            name: None,
            info_hash_v1: None,
            info_hash_v2: None,
            has_metadata: false,
        };
        assert_eq!(
            alternate_hash_for(&v1, &bencode_only, &[v1.clone(), v2.clone()]),
            Some(v2)
        );
        assert_eq!(alternate_hash_for(&v1, &bencode_only, &[]), None);
    }

    #[test]
    fn downloader_warning_codes_distinguish_response_and_snapshot_limits() {
        let response_too_large = ClientError::ResponseTooLarge { limit: 1024 };
        assert_eq!(client_error_code(&response_too_large), "response_too_large");
        assert_eq!(
            client_error_message(&response_too_large),
            "下载器响应体超过大小上限"
        );
        let snapshot_limit = ClientError::SnapshotLimit {
            limit: "total file count",
        };
        assert_eq!(client_error_code(&snapshot_limit), "snapshot_too_large");
        assert_eq!(
            client_error_message(&snapshot_limit),
            "下载器快照超过安全上限"
        );
        let other = ClientError::InvalidResponse("boom".to_owned());
        assert_eq!(client_error_code(&other), "downloader_error");
    }

    #[test]
    fn login_rejected_message_names_all_causes_without_raw_response() {
        let error = ClientError::AuthRejected(
            "qBittorrent login returned HTTP 403: Your IP address has been banned".to_owned(),
        );
        let mapped = map_client_error(&error, "downloader_error", "下载器");
        assert_eq!(
            mapped.message(),
            "下载器登录被拒绝：账号密码错误、输错次数太多被暂时封禁，或下载器不允许从这个地址访问"
        );
        assert!(!mapped.message().contains("banned"));
    }
}
