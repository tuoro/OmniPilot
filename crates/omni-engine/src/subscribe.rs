//! 订阅管理器与有界定时调度器。
//!
//! 单次检查流程：有界进程内重入守卫 → 活跃媒体服务器判重（电影看有没有，剧集按集合并；
//! 离线优雅降级）→ [`SearchEngine`] 搜索 → 画质/分辨率过滤与 [`omni_engine::score_context`]
//! 评分优选 → 以订阅所有者身份调用 [`DownloadService::submit_download`] →
//! 更新已下载集数/检查时间/错误摘要/完结状态并发布事件。
//!
//! 调度器是单个 `tokio::spawn` 循环：每 60 秒拉取 `next_check_at <= now` 的前 16 条
//! `active` 订阅，经 `Semaphore(2)` 有界并发执行检查，绝不无界 spawn。

use std::collections::HashSet;
use std::fmt::{self, Debug};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use omni_clients::{HttpClient, MediaLibraryQuery, MediaServerClient};
use omni_core::{Event, EventBus, MediaType};
use omni_storage::{
    CheckStateUpdate, DownloadTaskRepo, DownloaderRepo, MAX_EPISODE_NUMBER, MediaServerRepo,
    NewSubscription, PriorityProfileRecord, PriorityProfileRepo, StorageError, SubscriptionPatch,
    SubscriptionRecord, SubscriptionRepo, SubscriptionStatus, User, UserRepo, episode_range,
    unix_now,
};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::download::{DownloadService, SubmitDownloadInput};
use crate::search::{
    MediaSearchQuery, PriorityProfileRules, SearchContext, SearchEngine, SearchQuery,
    matches_filter, parse_priority_profile_rules, score_context, score_context_with_rules,
};

/// 默认调度节拍（60 秒）。
pub const DEFAULT_SCHEDULER_TICK: Duration = Duration::from_secs(60);
/// 默认单批拉取上限。
pub const DEFAULT_SCHEDULER_BATCH: usize = 16;
/// 默认调度并发上限。
pub const DEFAULT_SCHEDULER_CONCURRENCY: usize = 2;
/// 同时进行的订阅检查上限。
const MAX_CHECK_IN_FLIGHT: usize = 64;
/// 订阅检查结果消息最大字符数。
const MAX_MESSAGE_CHARS: usize = 512;

/// 订阅服务错误。
#[derive(Debug, thiserror::Error)]
pub enum SubscribeError {
    /// 订阅不存在或对当前用户不可见。
    #[error("not found: {0}")]
    NotFound(String),
    /// 状态冲突（例如暂停中检查、并发重入）。
    #[error("conflict: {0}")]
    Conflict(String),
    /// 输入不合法。
    #[error("invalid {field}: {message}")]
    InvalidInput {
        /// 字段名。
        field: &'static str,
        /// 安全摘要。
        message: String,
    },
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// 内部错误。
    #[error("internal error: {0}")]
    Internal(String),
}

fn conflict(message: impl Into<String>) -> SubscribeError {
    SubscribeError::Conflict(message.into())
}

fn map_storage_error(error: StorageError) -> SubscribeError {
    match error {
        StorageError::Conflict(message) => SubscribeError::Conflict(message),
        other => SubscribeError::Storage(other),
    }
}

fn invalid(field: &'static str, message: impl Into<String>) -> SubscribeError {
    SubscribeError::InvalidInput {
        field,
        message: message.into(),
    }
}

/// 失败后的最大重试间隔（秒）：下一次检查取巡检间隔与该值的较小者。
const FAILURE_RETRY_MAX_SECS: i64 = 1_800;

/// 单次订阅检查结果。
#[derive(Debug, Clone, Serialize)]
pub struct SubscriptionCheckResult {
    /// 检查后的订阅记录（已落库）。
    pub subscription: SubscriptionRecord,
    /// 是否实际执行了检查（已完结的订阅为 `false`）。
    pub checked: bool,
    /// 是否命中媒体库已有条目（剧集需这一季集数齐全才命中；命中后自动完结并跳过推种）。
    pub library_hit: bool,
    /// 是否成功提交了下载。
    pub submitted: bool,
    /// 被选中种子的标题（若提交成功）。
    pub torrent_title: Option<String>,
    /// 被选中种子的 info hash（若提交成功）。
    pub info_hash: Option<String>,
    /// 本次新覆盖的集号。
    pub new_episodes: Vec<u32>,
    /// 订阅是否已完结。
    pub completed: bool,
    /// 人类可读的结果摘要（`submitted` / `no_candidates` / `library_present` 等）。
    pub message: String,
}

/// 订阅服务：权限隔离、检查闭环与调度共享。
#[derive(Clone)]
pub struct SubscriptionService {
    subscriptions: SubscriptionRepo,
    users: UserRepo,
    downloaders: DownloaderRepo,
    media_servers: MediaServerRepo,
    search: SearchEngine,
    downloads: DownloadService,
    tasks: DownloadTaskRepo,
    http: HttpClient,
    events: EventBus,
    priority_profiles: PriorityProfileRepo,
    in_flight: Arc<Mutex<HashSet<i64>>>,
}

impl Debug for SubscriptionService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubscriptionService")
            .field(
                "in_flight",
                &self
                    .in_flight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
            )
            .finish()
    }
}

impl SubscriptionService {
    /// 构造订阅服务。
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        subscriptions: SubscriptionRepo,
        users: UserRepo,
        downloaders: DownloaderRepo,
        media_servers: MediaServerRepo,
        search: SearchEngine,
        downloads: DownloadService,
        tasks: DownloadTaskRepo,
        http: HttpClient,
        events: EventBus,
        priority_profiles: PriorityProfileRepo,
    ) -> Self {
        Self {
            subscriptions,
            users,
            downloaders,
            media_servers,
            search,
            downloads,
            tasks,
            http,
            events,
            priority_profiles,
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn owner_filter(actor: &User) -> Option<i64> {
        if actor.is_superuser {
            None
        } else {
            Some(actor.id)
        }
    }

    fn visible_to(actor: &User, record: &SubscriptionRecord) -> bool {
        actor.is_superuser || record.user_id == actor.id
    }

    /// 分页列出当前用户可见的订阅（普通用户仅自己的，超管全量）。
    pub async fn list(
        &self,
        actor: &User,
        status: Option<SubscriptionStatus>,
        media_type: Option<MediaType>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<SubscriptionRecord>, u64), SubscribeError> {
        let (items, total) = self
            .subscriptions
            .list_page(
                Self::owner_filter(actor),
                status,
                media_type,
                page,
                page_size,
            )
            .await?;
        Ok((items, total))
    }

    /// 按主键读取当前用户可见的订阅。
    pub async fn get(&self, actor: &User, id: i64) -> Result<SubscriptionRecord, SubscribeError> {
        let record = self
            .subscriptions
            .get_by_id(id)
            .await?
            .ok_or_else(|| SubscribeError::NotFound("subscription not found".to_owned()))?;
        if !Self::visible_to(actor, &record) {
            return Err(SubscribeError::NotFound(
                "subscription not found".to_owned(),
            ));
        }
        Ok(record)
    }

    /// 创建属于当前用户的订阅。
    pub async fn create(
        &self,
        actor: &User,
        mut input: NewSubscription,
    ) -> Result<SubscriptionRecord, SubscribeError> {
        if input.status == SubscriptionStatus::Completed {
            return Err(invalid(
                "status",
                "a new subscription cannot be created as completed",
            ));
        }
        input.user_id = actor.id;
        self.validate_downloader(input.downloader_id).await?;
        self.subscriptions
            .create(&input)
            .await
            .map_err(SubscribeError::from)
    }

    /// 更新当前用户可见的订阅（`id + user_id` 原子隔离）。
    pub async fn update(
        &self,
        actor: &User,
        id: i64,
        patch: &SubscriptionPatch,
    ) -> Result<SubscriptionRecord, SubscribeError> {
        if let Some(Some(downloader_id)) = patch.downloader_id {
            self.validate_downloader(Some(downloader_id)).await?;
        }
        self.subscriptions
            .update(id, Self::owner_filter(actor), patch)
            .await
            .map_err(map_storage_error)?
            .ok_or_else(|| SubscribeError::NotFound("subscription not found".to_owned()))
    }

    /// 删除当前用户可见的订阅（`id + user_id` 原子隔离）。
    pub async fn delete(&self, actor: &User, id: i64) -> Result<(), SubscribeError> {
        let deleted = self
            .subscriptions
            .delete(id, Self::owner_filter(actor))
            .await?;
        if deleted {
            Ok(())
        } else {
            Err(SubscribeError::NotFound(
                "subscription not found".to_owned(),
            ))
        }
    }

    /// 暂停订阅（幂等）。
    pub async fn pause(&self, actor: &User, id: i64) -> Result<(), SubscribeError> {
        let updated = self
            .subscriptions
            .pause(id, Self::owner_filter(actor))
            .await
            .map_err(map_storage_error)?;
        if updated.is_none() {
            return Err(SubscribeError::NotFound(
                "subscription not found".to_owned(),
            ));
        }
        Ok(())
    }

    /// 恢复订阅（重新激活并立即进入调度窗口）；已完成订阅拒绝恢复。
    pub async fn resume(&self, actor: &User, id: i64) -> Result<(), SubscribeError> {
        let updated = self
            .subscriptions
            .resume(id, Self::owner_filter(actor))
            .await
            .map_err(map_storage_error)?;
        if updated.is_some() {
            return Ok(());
        }
        let existing = self.subscriptions.get_by_id(id).await?;
        match existing {
            Some(record) if Self::visible_to(actor, &record) => {
                Err(conflict("completed subscription cannot be resumed"))
            }
            _ => Err(SubscribeError::NotFound(
                "subscription not found".to_owned(),
            )),
        }
    }

    async fn validate_downloader(&self, downloader_id: Option<i64>) -> Result<(), SubscribeError> {
        let Some(downloader_id) = downloader_id else {
            return Ok(());
        };
        let Some(downloader) = self.downloaders.get_by_id(downloader_id).await? else {
            return Err(invalid("downloader_id", "downloader does not exist"));
        };
        if !downloader.is_active {
            return Err(invalid("downloader_id", "downloader is not active"));
        }
        Ok(())
    }

    /// 加载订阅绑定的优先级方案；未绑定时回退全局默认方案；两者均不存在时
    /// 回退内置默认权重（`Ok(None)`）。
    ///
    /// 数据库读取失败或规则 JSON 损坏返回 `Err`，调用方必须 fail-closed 跳过
    /// 本轮提交，绝不静默跳过方案中的 `free_only` / `exclude_hr` / `max_size_gb`
    /// 等硬过滤。
    async fn load_profile_rules(
        &self,
        profile_id: Option<i64>,
    ) -> Result<Option<PriorityProfileRules>, String> {
        let record: Option<PriorityProfileRecord> = match profile_id {
            Some(id) => match self.priority_profiles.get_by_id(id).await {
                Ok(Some(record)) => Some(record),
                Ok(None) => self
                    .priority_profiles
                    .get_default()
                    .await
                    .map_err(|error| format!("default priority profile lookup failed: {error}"))?,
                Err(error) => {
                    return Err(format!("priority profile {id} lookup failed: {error}"));
                }
            },
            None => self
                .priority_profiles
                .get_default()
                .await
                .map_err(|error| format!("default priority profile lookup failed: {error}"))?,
        };
        let Some(record) = record else {
            return Ok(None);
        };
        parse_priority_profile_rules(&record.rules_json)
            .map(Some)
            .map_err(|error| format!("priority profile {} rules invalid: {error}", record.id))
    }

    /// 立即执行一次订阅检查（权限：仅所有者或超级管理员）。
    pub async fn check_subscription(
        &self,
        actor: &User,
        id: i64,
    ) -> Result<SubscriptionCheckResult, SubscribeError> {
        let record = self.get(actor, id).await?;
        self.run_check(record, None).await
    }

    /// 调度器入口：按主键检查（仅处理仍为 `active` 的订阅）。
    pub async fn check_due(&self, id: i64) -> Result<(), SubscribeError> {
        self.check_due_with_cancel(id, None).await
    }

    async fn check_due_with_cancel(
        &self,
        id: i64,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), SubscribeError> {
        let Some(record) = self.subscriptions.get_by_id(id).await? else {
            return Ok(());
        };
        if record.status != SubscriptionStatus::Active {
            return Ok(());
        }
        self.run_check(record, cancel).await.map(|_| ())
    }

    async fn run_check(
        &self,
        mut record: SubscriptionRecord,
        cancel: Option<&CancellationToken>,
    ) -> Result<SubscriptionCheckResult, SubscribeError> {
        let _guard = CheckGuard::try_enter(Arc::clone(&self.in_flight), record.id)?;
        if record.status == SubscriptionStatus::Completed {
            return Ok(SubscriptionCheckResult {
                subscription: record,
                checked: false,
                library_hit: false,
                submitted: false,
                torrent_title: None,
                info_hash: None,
                new_episodes: Vec::new(),
                completed: true,
                message: "already_completed".to_owned(),
            });
        }
        if record.status == SubscriptionStatus::Paused {
            return Err(conflict("subscription is paused"));
        }
        let owner = match self.users.get_by_id(record.user_id).await? {
            Some(owner) if owner.is_active => owner,
            _ => {
                let message = "owner_inactive";
                return self
                    .finish(
                        record.clone(),
                        record.downloaded_episodes.clone(),
                        CheckOutcome {
                            library_hit: false,
                            submitted: false,
                            torrent_title: None,
                            info_hash: None,
                            new_episodes: Vec::new(),
                            message: message.to_owned(),
                            status: SubscriptionStatus::Active,
                            last_error: Some(message.to_owned()),
                        },
                    )
                    .await;
            }
        };

        // 0. 历史已覆盖全部集数：无需访问媒体库或搜索，直接完结。电影不走这里
        //    （`is_completed` 对电影恒为真），避免“没找到电影”被误判完结。
        if record.media_type == MediaType::Tv && is_completed(&record, &record.downloaded_episodes)
        {
            return self
                .finish(
                    record.clone(),
                    record.downloaded_episodes.clone(),
                    CheckOutcome {
                        library_hit: false,
                        submitted: false,
                        torrent_title: None,
                        info_hash: None,
                        new_episodes: Vec::new(),
                        message: "episodes_complete".to_owned(),
                        status: SubscriptionStatus::Completed,
                        last_error: None,
                    },
                )
                .await;
        }

        // 1. 活跃媒体服务器快速判重（离线优雅降级）。
        if self.library_complete(&mut record).await {
            return self
                .finish(
                    record.clone(),
                    record.downloaded_episodes.clone(),
                    CheckOutcome {
                        library_hit: true,
                        submitted: false,
                        torrent_title: None,
                        info_hash: None,
                        new_episodes: Vec::new(),
                        message: "library_present".to_owned(),
                        status: SubscriptionStatus::Completed,
                        last_error: None,
                    },
                )
                .await;
        }

        // 2. 搜索（优先按媒体 ID，失败或缺失时回退标题搜索）。
        let site_ids = if record.site_ids.is_empty() {
            None
        } else {
            Some(record.site_ids.clone())
        };
        let mut outcome = None;
        if !record.media_id.trim().is_empty() {
            let query = MediaSearchQuery {
                media_id: record.media_id.clone(),
                media_source: record.media_source.clone(),
                media_type: Some(record.media_type),
                area: None,
                season: record.season.and_then(|value| u32::try_from(value).ok()),
                site_ids: site_ids.clone(),
                site_page: 0,
                user_id: Some(record.user_id),
                include_candidates: true,
            };
            match self.search.search_media(query).await {
                Ok(result) => outcome = Some(result),
                Err(error) => {
                    tracing::debug!(
                        subscription_id = record.id,
                        "media search failed; falling back to title search: {error}"
                    );
                }
            }
        }
        if outcome.is_none() {
            let query = SearchQuery {
                keyword: record.title.clone(),
                media_type: Some(record.media_type),
                site_page: 0,
                site_ids,
                user_id: Some(record.user_id),
                include_candidates: true,
            };
            match self.search.search_title(query).await {
                Ok(result) => outcome = Some(result),
                Err(error) => {
                    let message = truncate_message(&format!("search_failed: {error}"));
                    return self
                        .finish(
                            record.clone(),
                            record.downloaded_episodes.clone(),
                            CheckOutcome {
                                library_hit: false,
                                submitted: false,
                                torrent_title: None,
                                info_hash: None,
                                new_episodes: Vec::new(),
                                message: message.clone(),
                                status: SubscriptionStatus::Active,
                                last_error: Some(message),
                            },
                        )
                        .await;
                }
            }
        }
        let Some(outcome) = outcome else {
            return Err(SubscribeError::Internal(
                "search produced no outcome".to_owned(),
            ));
        };
        if search_all_sites_failed(&outcome) {
            let message = "search_failed: all_sites_failed";
            return self
                .finish(
                    record.clone(),
                    record.downloaded_episodes.clone(),
                    CheckOutcome {
                        library_hit: false,
                        submitted: false,
                        torrent_title: None,
                        info_hash: None,
                        new_episodes: Vec::new(),
                        message: message.to_owned(),
                        status: SubscriptionStatus::Active,
                        last_error: Some(message.to_owned()),
                    },
                )
                .await;
        }

        // 3. 过滤 + 评分优选：绑定方案 > 全局默认方案 > 内置默认权重，
        //    与订阅自身的 quality_filter / resolution_filter 叠加生效。
        let profile_rules = match self.load_profile_rules(record.priority_profile_id).await {
            Ok(rules) => rules,
            Err(error) => {
                // fail-closed：方案读取/解析异常时跳过本轮提交，避免绕过方案硬过滤。
                tracing::warn!(
                    subscription_id = record.id,
                    priority_profile_id = record.priority_profile_id,
                    "priority profile unavailable; skipping submission this round: {error}"
                );
                let message = "priority_profile_unavailable";
                return self
                    .finish(
                        record.clone(),
                        record.downloaded_episodes.clone(),
                        CheckOutcome {
                            library_hit: false,
                            submitted: false,
                            torrent_title: None,
                            info_hash: None,
                            new_episodes: Vec::new(),
                            message: message.to_owned(),
                            status: SubscriptionStatus::Active,
                            last_error: Some(message.to_owned()),
                        },
                    )
                    .await;
            }
        };
        let season_submitted = match record.season {
            Some(season)
                if record.total_episodes.is_none() && !record.downloaded_episodes.is_empty() =>
            {
                self.tasks
                    .has_tv_submission(
                        record.user_id,
                        &record.media_source,
                        &record.media_id,
                        season,
                    )
                    .await?
            }
            _ => false,
        };
        let mut best: Option<CandidatePlan> = None;
        for context in &outcome.results {
            let Some(plan) =
                plan_candidate(context, &record, season_submitted, profile_rules.as_ref())
            else {
                continue;
            };
            let better = match &best {
                None => true,
                Some(current) => {
                    (plan.score, plan.seeders, plan.size)
                        > (current.score, current.seeders, current.size)
                }
            };
            if better {
                best = Some(plan);
            }
        }
        let Some(plan) = best else {
            return self
                .finish(
                    record.clone(),
                    record.downloaded_episodes.clone(),
                    CheckOutcome {
                        library_hit: false,
                        submitted: false,
                        torrent_title: None,
                        info_hash: None,
                        new_episodes: Vec::new(),
                        message: "no_candidates".to_owned(),
                        status: SubscriptionStatus::Active,
                        last_error: None,
                    },
                )
                .await;
        };

        // 4. 合并集数并重新确认订阅仍为 active（未被暂停/删除/修改）。
        let mut episodes = record.downloaded_episodes.clone();
        episodes.extend(plan.new_episodes.iter().copied());
        episodes.sort_unstable();
        episodes.dedup();
        let current = self
            .subscriptions
            .get_by_id(record.id)
            .await?
            .ok_or_else(|| SubscribeError::NotFound("subscription not found".to_owned()))?;
        if current.status != SubscriptionStatus::Active
            || current.user_id != record.user_id
            || current.updated_at != record.updated_at
        {
            return Err(conflict("subscription changed during check"));
        }

        // 5. 以订阅所有者身份提交下载。进入外部副作用前检查调度器取消信号：
        // 已取消则零副作用安全早退；一旦进入 submit_download，scheduler 停机
        // 不再中途 drop 本次检查，而是在宽限期内等待 upsert/CAS 落盘完成。
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(conflict("subscription check cancelled before submission"));
        }
        let input = SubmitDownloadInput {
            enclosure: Some(plan.enclosure.clone()),
            torrent_cache_hash: None,
            site_id: plan.site_id,
            downloader_id: record.downloader_id,
            media_type: Some(record.media_type),
            media_source: Some(record.media_source.clone()),
            media_id: Some(record.media_id.clone()),
            season: record.season,
            episodes: plan.episodes_text.clone(),
            title: Some(plan.torrent_title.clone()),
            save_path: record.save_path.clone(),
            category: None,
            tags: None,
            paused: false,
            ratio_limit: None,
            seeding_time_limit: None,
            download_limit: None,
            upload_limit: None,
        };
        match self
            .downloads
            .submit_download_background(&owner, input)
            .await
        {
            Ok(submission) => {
                let season_pack = record.media_type == MediaType::Tv
                    && record.total_episodes.is_none()
                    && plan.new_episodes.is_empty();
                let completed = is_completed(&record, &episodes) || season_pack;
                let status = if completed {
                    SubscriptionStatus::Completed
                } else {
                    SubscriptionStatus::Active
                };
                self.finish(
                    record,
                    episodes,
                    CheckOutcome {
                        library_hit: false,
                        submitted: true,
                        torrent_title: Some(plan.torrent_title),
                        info_hash: Some(submission.task.info_hash),
                        new_episodes: plan.new_episodes,
                        message: "submitted".to_owned(),
                        status,
                        last_error: None,
                    },
                )
                .await
            }
            Err(error) => {
                let message = truncate_message(&format!("submit_failed: {error}"));
                self.finish(
                    record.clone(),
                    record.downloaded_episodes.clone(),
                    CheckOutcome {
                        library_hit: false,
                        submitted: false,
                        torrent_title: Some(plan.torrent_title),
                        info_hash: None,
                        new_episodes: Vec::new(),
                        message: message.clone(),
                        status: SubscriptionStatus::Active,
                        last_error: Some(message),
                    },
                )
                .await
            }
        }
    }

    /// 媒体库是否已经齐全。剧集先把库里这一季实际存在的集号并进 `downloaded_episodes`，
    /// 后续选种与保存沿用同一份记录；有集数偏移时分不清库里的集号对应哪一集
    /// （我们入库的文件用原始集号，用户整理的可能是换算后的），不查媒体库，只看下载历史。
    async fn library_complete(&self, record: &mut SubscriptionRecord) -> bool {
        if record.media_type == MediaType::Tv && record.episode_offset != 0 {
            return false;
        }
        let servers = match self.media_servers.list_active_limited(64).await {
            Ok(servers) => servers,
            Err(error) => {
                tracing::debug!(
                    subscription_id = record.id,
                    "media server list failed: {error}"
                );
                return false;
            }
        };
        let query = MediaLibraryQuery::new(
            record.title.clone(),
            record.year,
            record.media_type,
            record.media_source.clone(),
            record.media_id.clone(),
        );
        for server in servers {
            let lookup = match MediaServerClient::from_record(self.http.clone(), &server) {
                // 剧集一定有季号（创建、修改、恢复都校验过），没有季号的就是电影。
                Ok(client) => match record.season {
                    Some(season) => client.library_episodes(&query, season).await.map(|found| {
                        record.downloaded_episodes.extend(found);
                        record.downloaded_episodes.sort_unstable();
                        record.downloaded_episodes.dedup();
                        is_completed(record, &record.downloaded_episodes)
                    }),
                    None => client.has_item(&query).await,
                },
                Err(error) => Err(error),
            };
            match lookup {
                Ok(true) => return true,
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(server_id = server.id, "media server lookup failed: {error}");
                }
            }
        }
        false
    }

    async fn finish(
        &self,
        record: SubscriptionRecord,
        episodes: Vec<u32>,
        outcome: CheckOutcome,
    ) -> Result<SubscriptionCheckResult, SubscribeError> {
        let now = unix_now();
        let completed = outcome.status == SubscriptionStatus::Completed;
        let interval = if outcome.last_error.is_some() && !completed {
            record.check_interval_secs.min(FAILURE_RETRY_MAX_SECS)
        } else {
            record.check_interval_secs
        };
        let updated = self
            .subscriptions
            .update_check_state(
                record.id,
                record.user_id,
                record.updated_at,
                &CheckStateUpdate {
                    downloaded_episodes: &episodes,
                    status: outcome.status,
                    last_checked_at: now,
                    next_check_at: now.saturating_add(interval),
                    last_error: outcome.last_error.as_deref(),
                },
            )
            .await?;
        let Some(updated) = updated else {
            let still_exists = self.subscriptions.get_by_id(record.id).await?.is_some();
            return Err(if still_exists {
                conflict("subscription changed during check")
            } else {
                SubscribeError::NotFound("subscription not found".to_owned())
            });
        };
        self.events.publish(Event::subscription_checked(
            record.id,
            record.user_id,
            outcome.status.as_str(),
            outcome.submitted,
            completed,
        ));
        Ok(SubscriptionCheckResult {
            subscription: updated,
            checked: true,
            library_hit: outcome.library_hit,
            submitted: outcome.submitted,
            torrent_title: outcome.torrent_title,
            info_hash: outcome.info_hash,
            new_episodes: outcome.new_episodes,
            completed,
            message: outcome.message,
        })
    }
}

struct CheckOutcome {
    library_hit: bool,
    submitted: bool,
    torrent_title: Option<String>,
    info_hash: Option<String>,
    new_episodes: Vec<u32>,
    message: String,
    status: SubscriptionStatus,
    last_error: Option<String>,
}

struct CheckGuard {
    set: Arc<Mutex<HashSet<i64>>>,
    id: i64,
}

impl CheckGuard {
    fn try_enter(set: Arc<Mutex<HashSet<i64>>>, id: i64) -> Result<Self, SubscribeError> {
        let mut guard = set.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.contains(&id) {
            return Err(conflict("subscription check already in progress"));
        }
        if guard.len() >= MAX_CHECK_IN_FLIGHT {
            return Err(conflict("too many subscription checks in progress"));
        }
        guard.insert(id);
        drop(guard);
        Ok(Self { set, id })
    }
}

impl Drop for CheckGuard {
    fn drop(&mut self) {
        let mut guard = self.set.lock().unwrap_or_else(PoisonError::into_inner);
        guard.remove(&self.id);
    }
}

struct CandidatePlan {
    torrent_title: String,
    enclosure: String,
    site_id: Option<i64>,
    episodes_text: Option<String>,
    new_episodes: Vec<u32>,
    score: i64,
    seeders: u32,
    size: u64,
}

/// 没有任何站点给出结果：至少一个报错或在冷却中，且没有一个成功（查到零条也算成功）。
fn search_all_sites_failed(outcome: &crate::search::SearchOutcome) -> bool {
    let sites = &outcome.diagnostics.searched_sites;
    let any = |attempted: bool, names: &[&str]| {
        sites
            .iter()
            .any(|site| site.attempted == attempted && names.contains(&site.outcome.as_str()))
    };
    outcome.results.is_empty()
        && !any(true, &["success", "empty"])
        && (any(true, &["error"]) || any(false, &["cooldown"]))
}

fn truncate_message(raw: &str) -> String {
    raw.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_MESSAGE_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn normalize_filter_text(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn resolution_alternatives(token: &str) -> &'static [&'static str] {
    match token {
        "4k" | "uhd" | "2160" => &["2160p", "4k"],
        "2160p" => &["4k"],
        "fhd" => &["1080p"],
        _ => &[],
    }
}

fn filter_matches(filter: Option<&str>, text: &str, resolution: bool) -> bool {
    let Some(filter) = filter.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    let tokens: Vec<&str> = filter
        .split([',', ' ', ';', '|', '/'])
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return true;
    }
    tokens.iter().any(|token| {
        let normalized = normalize_filter_text(token);
        if normalized.is_empty() {
            return false;
        }
        if text.contains(&normalized) {
            return true;
        }
        resolution
            && resolution_alternatives(&normalized)
                .iter()
                .any(|alternative| text.contains(alternative))
    })
}

fn join_episodes(episodes: &[u32]) -> Option<String> {
    let joined = episodes
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if joined.is_empty() || joined.len() > 200 {
        None
    } else {
        Some(joined)
    }
}

fn is_completed(record: &SubscriptionRecord, episodes: &[u32]) -> bool {
    match record.media_type {
        MediaType::Movie => true,
        MediaType::Tv => record
            .total_episodes
            .and_then(|total| episode_range(record.episode_offset, total))
            .is_some_and(|range| {
                let covered = episodes.iter().filter(|episode| range.contains(episode));
                covered.count() == range.count()
            }),
        _ => false,
    }
}

fn plan_candidate(
    context: &SearchContext,
    record: &SubscriptionRecord,
    season_submitted: bool,
    profile: Option<&PriorityProfileRules>,
) -> Option<CandidatePlan> {
    let torrent = context.torrent_info.as_ref()?;
    let enclosure = torrent
        .enclosure
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_owned();
    let meta = context.meta_info.as_ref();
    if let Some(meta) = meta {
        if matches!(meta.media_type, MediaType::Movie | MediaType::Tv)
            && meta.media_type != record.media_type
        {
            return None;
        }
    }
    let mut text = String::new();
    if let Some(meta) = meta {
        for part in [
            meta.name.as_str(),
            meta.en_name.as_str(),
            meta.cn_name.as_str(),
            meta.title.as_str(),
            meta.resource_type.as_str(),
            meta.resource_effect.as_str(),
            meta.resource_pix.as_str(),
            meta.video_encode.as_str(),
            meta.audio_encode.as_str(),
            meta.web_source.as_str(),
        ] {
            text.push(' ');
            text.push_str(part);
        }
    }
    text.push(' ');
    text.push_str(torrent.title.as_deref().unwrap_or(""));
    text.push(' ');
    text.push_str(torrent.description.as_deref().unwrap_or(""));
    let normalized_text = normalize_filter_text(&text);
    if !filter_matches(record.quality_filter.as_deref(), &normalized_text, false) {
        return None;
    }
    if !filter_matches(record.resolution_filter.as_deref(), &normalized_text, true) {
        return None;
    }
    if let Some(rules) = profile {
        if !matches_filter(context, &rules.filter) {
            return None;
        }
    }

    let mut new_episodes: Vec<u32> = Vec::new();
    let mut episodes_text = None;
    if record.media_type == MediaType::Tv {
        let downloaded: HashSet<u32> = record.downloaded_episodes.iter().copied().collect();
        let candidate_season = meta.and_then(|meta| meta.begin_season);
        if let Some(found) = candidate_season {
            if record.season != Some(found) {
                return None;
            }
        }
        let raw_begin = meta.and_then(|meta| meta.begin_episode);
        let raw_end = meta.and_then(|meta| meta.end_episode);
        if let Some(raw_begin) = raw_begin {
            let raw_end = raw_end.unwrap_or(raw_begin);
            // 发布标题中的集号按订阅偏移换算为逻辑集号；只取有效范围内的部分，
            // 溢出或完全越界视为不匹配，绝不 panic 或写入负集号。
            let offset = record.episode_offset;
            let wanted =
                episode_range(offset, record.total_episodes.unwrap_or(MAX_EPISODE_NUMBER))?;
            let begin = raw_begin
                .checked_add(offset)?
                .max(i64::from(*wanted.start()));
            let end = raw_end.checked_add(offset)?.min(i64::from(*wanted.end()));
            new_episodes.extend(
                (begin..=end)
                    .filter_map(|episode| u32::try_from(episode).ok())
                    .filter(|episode| !downloaded.contains(episode)),
            );
            if new_episodes.is_empty() {
                return None;
            }
            episodes_text = join_episodes(&new_episodes);
        } else {
            match record.total_episodes {
                Some(total) => {
                    new_episodes.extend(
                        episode_range(record.episode_offset, total)?
                            .filter(|episode| !downloaded.contains(episode)),
                    );
                    if new_episodes.is_empty() {
                        return None;
                    }
                    episodes_text = join_episodes(&new_episodes);
                }
                _ => {
                    // 覆盖率未知的整季包：已有集数且自己提交过这一季时不再重复推种。
                    if season_submitted {
                        return None;
                    }
                }
            }
        }
    }
    let torrent_title = torrent
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| record.title.clone());
    let score = match profile {
        Some(rules) => score_context_with_rules(context, rules).total,
        None => score_context(context).total,
    };
    Some(CandidatePlan {
        torrent_title,
        enclosure,
        site_id: torrent.site,
        episodes_text,
        new_episodes,
        score,
        seeders: torrent.seeders,
        size: torrent.size,
    })
}

/// 调度器默认停机等待上限（5 秒）。
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 有界后台定时调度器（`Clone` 仅增引用计数，共享同一后台循环）。
#[derive(Clone)]
pub struct SubscriptionScheduler {
    inner: Arc<SchedulerInner>,
}

struct SchedulerInner {
    service: SubscriptionService,
    tick: Duration,
    batch: usize,
    concurrency: usize,
    shutdown_timeout: Duration,
    shutdown: CancellationToken,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Debug for SubscriptionScheduler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubscriptionScheduler")
            .field("tick", &self.inner.tick)
            .field("batch", &self.inner.batch)
            .field("concurrency", &self.inner.concurrency)
            .field("shutdown", &self.inner.shutdown.is_cancelled())
            .finish()
    }
}

impl SubscriptionScheduler {
    /// 构造调度器（不会自动启动；调用 [`Self::start`]）。
    #[must_use]
    pub fn new(
        service: SubscriptionService,
        tick: Duration,
        batch: usize,
        concurrency: usize,
    ) -> Self {
        Self::with_shutdown_timeout(service, tick, batch, concurrency, DEFAULT_SHUTDOWN_TIMEOUT)
    }

    /// 构造调度器并自定义停机等待上限（用于测试/特殊部署）。
    #[must_use]
    pub fn with_shutdown_timeout(
        service: SubscriptionService,
        tick: Duration,
        batch: usize,
        concurrency: usize,
        shutdown_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(SchedulerInner {
                service,
                tick: tick.max(Duration::from_millis(10)),
                batch: batch.clamp(1, 64),
                concurrency: concurrency.clamp(1, 8),
                shutdown_timeout: shutdown_timeout.max(Duration::from_millis(10)),
                shutdown: CancellationToken::new(),
                handle: Mutex::new(None),
            }),
        }
    }

    /// 启动单个调度循环（幂等：已运行时直接返回）。
    pub fn start(&self) {
        self.inner.start();
    }

    /// 优雅停机：取消循环并在有界超时内等待在途检查结束；超时后显式 abort。
    pub async fn shutdown(&self) {
        self.inner.shutdown().await;
    }

    /// 是否已取消。
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.inner.shutdown.is_cancelled()
    }
}

impl SchedulerInner {
    fn start(&self) {
        let mut guard = self.handle.lock().unwrap_or_else(PoisonError::into_inner);
        if self.shutdown.is_cancelled() {
            return;
        }
        if guard.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let token = self.shutdown.child_token();
        let service = self.service.clone();
        let tick = self.tick;
        let batch = self.batch;
        let concurrency = self.concurrency;
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(tick);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    _ = interval.tick() => {}
                }
                let due = tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    due = service.subscriptions.list_due(unix_now(), batch as u32) => match due {
                        Ok(due) => due,
                        Err(error) => {
                            tracing::debug!("subscription due query failed: {error}");
                            continue;
                        }
                    }
                };
                if due.is_empty() {
                    continue;
                }
                if token.is_cancelled() {
                    break;
                }
                let semaphore = Arc::new(Semaphore::new(concurrency));
                let mut tasks = FuturesUnordered::new();
                for record in due {
                    let service = service.clone();
                    let semaphore = Arc::clone(&semaphore);
                    let task_token = token.clone();
                    tasks.push(async move {
                        let permit = tokio::select! {
                            biased;
                            _ = task_token.cancelled() => return,
                            permit = semaphore.acquire_owned() => permit,
                        };
                        let Ok(_permit) = permit else {
                            return;
                        };
                        // 不在此处 select! 取消 check_due：已进入 submit_download 的
                        // 检查必须跑完 upsert + CAS 写回；尚未提交的检查会在
                        // run_check 的取消检查点安全早退。
                        if let Err(error) = service
                            .check_due_with_cancel(record.id, Some(&task_token))
                            .await
                        {
                            tracing::debug!(
                                subscription_id = record.id,
                                "scheduled check skipped: {error}"
                            );
                        }
                    });
                }
                loop {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            // 停机宽限期：等待所有在途检查自然结束（已提交的会写完
                            // 数据库，未提交的会在取消检查点零副作用退出）。
                            while tasks.next().await.is_some() {}
                            break;
                        }
                        next = tasks.next() => {
                            if next.is_none() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        *guard = Some(handle);
    }

    async fn shutdown(&self) {
        self.shutdown.cancel();
        let handle = {
            let mut guard = self.handle.lock().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        let Some(mut handle) = handle else {
            return;
        };
        if tokio::time::timeout(self.shutdown_timeout, &mut handle)
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_ms = u64::try_from(self.shutdown_timeout.as_millis()).unwrap_or(u64::MAX),
                "subscription scheduler shutdown timed out; aborting task"
            );
            handle.abort();
            let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
        }
    }
}

impl Drop for SchedulerInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        let handle = {
            let mut guard = self.handle.lock().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::TorrentInfo;

    fn tv_record(episode_offset: i64, downloaded: Vec<u32>) -> SubscriptionRecord {
        SubscriptionRecord {
            id: 1,
            user_id: 1,
            title: "Show".to_owned(),
            media_type: MediaType::Tv,
            media_source: "tmdb".to_owned(),
            media_id: "999".to_owned(),
            year: Some(2024),
            season: Some(2),
            episode_offset,
            total_episodes: None,
            downloaded_episodes: downloaded,
            quality_filter: None,
            resolution_filter: None,
            site_ids: Vec::new(),
            downloader_id: None,
            save_path: None,
            priority_profile_id: None,
            status: SubscriptionStatus::Active,
            check_interval_secs: 300,
            last_checked_at: None,
            next_check_at: 0,
            last_error: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn context(begin: i64, end: Option<i64>) -> SearchContext {
        let meta = omni_meta::MetaInfo {
            media_type: MediaType::Tv,
            name: "Show".to_owned(),
            begin_season: Some(2),
            begin_episode: Some(begin),
            end_episode: end,
            ..omni_meta::MetaInfo::default()
        };
        let torrent = TorrentInfo {
            enclosure: Some("https://example.test/show.torrent".to_owned()),
            title: Some("Show S02 E13".to_owned()),
            seeders: 10,
            size: 1_000,
            ..TorrentInfo::default()
        };
        SearchContext {
            meta_info: Some(Box::new(meta)),
            torrent_info: Some(Box::new(torrent)),
            ..SearchContext::default()
        }
    }

    fn season_pack_context() -> SearchContext {
        let mut context = context(1, None);
        if let Some(meta) = context.meta_info.as_mut() {
            meta.begin_episode = None;
            meta.end_episode = None;
        }
        context
    }

    #[test]
    fn long_season_history_and_totals_are_not_capped_at_one_thousand() {
        let mut record = tv_record(0, (1..=1_000).collect());
        record.total_episodes = Some(1_100);
        let plan = plan_candidate(&context(1_001, None), &record, false, None)
            .expect("episode 1001 must still be downloadable");
        assert_eq!(plan.new_episodes, vec![1_001]);
        let plan = plan_candidate(&season_pack_context(), &record, false, None)
            .expect("remaining season episodes must still be downloadable");
        assert_eq!(plan.new_episodes, (1_001..=1_100).collect::<Vec<_>>());

        let mut record = tv_record(0, (1..=1_100).collect());
        record.total_episodes = Some(1_100);
        assert!(is_completed(&record, &record.downloaded_episodes));
        assert!(plan_candidate(&context(1_101, None), &record, false, None).is_none());
    }

    #[test]
    fn maximum_episode_number_is_supported_with_unknown_total() {
        let mut record = tv_record(0, (1..=9_999).collect());
        record.total_episodes = Some(10_000);
        let plan = plan_candidate(&context(10_000, None), &record, false, None)
            .expect("episode 10000 must still be downloadable");
        assert_eq!(plan.new_episodes, vec![10_000]);

        let record = tv_record(0, Vec::new());
        let plan = plan_candidate(&context(10_000, None), &record, false, None)
            .expect("episode 10000 with unknown total");
        assert_eq!(plan.new_episodes, vec![10_000]);
        let plan = plan_candidate(&season_pack_context(), &record, false, None)
            .expect("unknown total still plans a season pack");
        assert!(plan.new_episodes.is_empty());
    }

    #[test]
    fn mismatched_season_is_rejected() {
        let mut record = tv_record(0, Vec::new());
        record.season = Some(1);
        assert!(plan_candidate(&context(13, None), &record, false, None).is_none());
    }

    #[test]
    fn episode_offset_maps_absolute_episode_to_logical_episode() {
        let record = tv_record(-12, Vec::new());
        let plan =
            plan_candidate(&context(13, None), &record, false, None).expect("candidate matches");
        assert_eq!(plan.new_episodes, vec![1]);
        assert_eq!(plan.episodes_text.as_deref(), Some("1"));
    }

    #[test]
    fn episode_offset_maps_absolute_range_to_logical_range() {
        let record = tv_record(-12, Vec::new());
        let plan =
            plan_candidate(&context(13, Some(14)), &record, false, None).expect("range matches");
        assert_eq!(plan.new_episodes, vec![1, 2]);
        assert_eq!(plan.episodes_text.as_deref(), Some("1,2"));
    }

    #[test]
    fn episode_offset_skips_already_downloaded_logical_episodes() {
        let record = tv_record(-12, vec![1]);
        let plan = plan_candidate(&context(13, Some(14)), &record, false, None)
            .expect("candidate matches");
        assert_eq!(plan.new_episodes, vec![2]);
    }

    #[test]
    fn episode_range_below_lower_bound_keeps_valid_part() {
        let record = tv_record(-12, Vec::new());
        let plan = plan_candidate(&context(12, Some(13)), &record, false, None)
            .expect("episode 0 is dropped but episode 1 remains");
        assert_eq!(plan.new_episodes, vec![1]);
        let plan = plan_candidate(&context(12, Some(14)), &record, false, None)
            .expect("valid part of a lower-bound range remains");
        assert_eq!(plan.new_episodes, vec![1, 2]);
    }

    #[test]
    fn empty_history_with_offsets_and_unknown_total_stays_within_max() {
        let mut record = tv_record(2_000, Vec::new());
        record.total_episodes = Some(10_000);
        let plan = plan_candidate(&season_pack_context(), &record, false, None)
            .expect("positive offset pack");
        assert_eq!(plan.new_episodes.len(), 8_000);
        assert_eq!(plan.new_episodes.first(), Some(&2_001));
        assert_eq!(plan.new_episodes.last(), Some(&10_000));

        let mut record = tv_record(-2_000, Vec::new());
        record.total_episodes = Some(10_000);
        let plan = plan_candidate(&season_pack_context(), &record, false, None)
            .expect("negative offset pack");
        assert_eq!(plan.new_episodes.len(), 10_000);
        assert_eq!(plan.new_episodes.first(), Some(&1));
        assert_eq!(plan.new_episodes.last(), Some(&10_000));

        let record = tv_record(2_000, Vec::new());
        let plan = plan_candidate(&context(1, None), &record, false, None)
            .expect("unknown total with positive offset");
        assert_eq!(plan.new_episodes, vec![2_001]);

        let record = tv_record(-2_000, Vec::new());
        let plan = plan_candidate(&context(2_001, None), &record, false, None)
            .expect("negative offset leaves episode 1");
        assert_eq!(plan.new_episodes, vec![1]);
        assert!(plan_candidate(&context(1, None), &record, false, None).is_none());
    }

    #[test]
    fn non_positive_episode_after_offset_is_rejected_without_panic() {
        let record = tv_record(-13, Vec::new());
        assert!(plan_candidate(&context(13, None), &record, false, None).is_none());
        let record = tv_record(-2_000, Vec::new());
        assert!(plan_candidate(&context(13, None), &record, false, None).is_none());
        assert!(plan_candidate(&context(13, Some(14)), &record, false, None).is_none());
    }

    #[test]
    fn episode_after_offset_overflowing_upper_bound_is_rejected() {
        let record = tv_record(2_000, Vec::new());
        assert!(plan_candidate(&context(10_000, None), &record, false, None).is_none());
        assert!(plan_candidate(&context(9_999, Some(10_000)), &record, false, None).is_none());
        let record = tv_record(0, Vec::new());
        assert!(plan_candidate(&context(13, None), &record, false, None).is_some());
        let record = tv_record(-12, Vec::new());
        let plan =
            plan_candidate(&context(13, None), &record, false, None).expect("matching season");
        assert_eq!(plan.new_episodes, vec![1]);
    }

    #[test]
    fn positive_offset_plans_only_reachable_episodes() {
        let mut record = tv_record(12, Vec::new());
        record.total_episodes = Some(24);
        let plan = plan_candidate(&context(1, None), &record, false, None).expect("single");
        assert_eq!(plan.new_episodes, vec![13]);
        let plan = plan_candidate(&context(1, Some(2)), &record, false, None).expect("range");
        assert_eq!(plan.new_episodes, vec![13, 14]);
        assert!(plan_candidate(&context(13, None), &record, false, None).is_none());
        let plan = plan_candidate(&season_pack_context(), &record, false, None).expect("pack");
        assert_eq!(plan.new_episodes, (13..=24).collect::<Vec<_>>());

        let mut record = tv_record(12, (13..=24).collect());
        record.total_episodes = Some(24);
        assert!(plan_candidate(&season_pack_context(), &record, false, None).is_none());
        let mut short = tv_record(12, Vec::new());
        short.total_episodes = Some(12);
        assert!(plan_candidate(&season_pack_context(), &short, false, None).is_none());

        let mut record = tv_record(0, Vec::new());
        record.total_episodes = Some(2);
        let plan = plan_candidate(&season_pack_context(), &record, false, None).expect("zero pack");
        assert_eq!(plan.new_episodes, vec![1, 2]);
        let mut record = tv_record(-12, Vec::new());
        record.total_episodes = Some(2);
        let plan =
            plan_candidate(&season_pack_context(), &record, false, None).expect("negative pack");
        assert_eq!(plan.new_episodes, vec![1, 2]);
    }

    #[test]
    fn offset_is_applied_before_episode_bounds_are_checked() {
        let record = tv_record(-2_000, Vec::new());
        let plan = plan_candidate(&context(12_000, None), &record, false, None)
            .expect("raw 12000 shifted to 10000");
        assert_eq!(plan.new_episodes, vec![10_000]);
        assert!(plan_candidate(&context(13_000, None), &record, false, None).is_none());
        let plan = plan_candidate(&context(12_000, Some(12_001)), &record, false, None)
            .expect("episode above 10000 is dropped but episode 10000 remains");
        assert_eq!(plan.new_episodes, vec![10_000]);
        let record = tv_record(12, Vec::new());
        assert!(plan_candidate(&context(0, None), &record, false, None).is_none());
        let record = tv_record(-13, Vec::new());
        let plan = plan_candidate(&context(13, Some(14)), &record, false, None)
            .expect("episode 0 is dropped but episode 1 remains");
        assert_eq!(plan.new_episodes, vec![1]);
    }
}
