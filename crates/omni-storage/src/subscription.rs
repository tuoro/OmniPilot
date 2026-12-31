//! 订阅仓储：按用户隔离的媒体订阅、去重集与到期调度查询。
//!
//! 同一 `(user_id, media_source, media_id, COALESCE(season, -1))` 在
//! `status != 'completed'` 时唯一；创建与更新在 `BEGIN IMMEDIATE` 事务内原子
//! 查重，并由部分唯一索引作为最后防线，冲突统一返回 [`StorageError::Conflict`]。

use std::fmt;
use std::str::FromStr;

use omni_core::MediaType;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

const SUBSCRIPTION_COLUMNS: &str = "id, user_id, title, media_type, media_source, media_id, year, \
    season, total_episodes, downloaded_episodes_json, quality_filter, resolution_filter, \
    site_ids_json, downloader_id, save_path, status, check_interval_secs, last_checked_at, \
    next_check_at, last_error, created_at, updated_at, priority_profile_id, episode_offset, \
    consecutive_failures, next_retry_at";

/// 已下载集数 JSON 数组的硬上限。
pub const MAX_DOWNLOADED_EPISODES: usize = 1_000;
/// 站点 ID 列表的硬上限。
pub const MAX_SUBSCRIPTION_SITE_IDS: usize = 200;
/// 订阅检查间隔下限（秒）。
pub const MIN_CHECK_INTERVAL_SECS: i64 = 300;
/// 订阅检查间隔上限（秒）。
pub const MAX_CHECK_INTERVAL_SECS: i64 = 604_800;
/// 总集数上限。
pub const MAX_TOTAL_EPISODES: i64 = 1_000;
/// 单集集号上限。
pub const MAX_EPISODE_NUMBER: i64 = 10_000;
/// 订阅集数偏移的绝对值上限。
pub const MAX_EPISODE_OFFSET: i64 = 2_000;
/// 标题最大字符数。
const MAX_TITLE_CHARS: usize = 256;
/// 媒体 ID 最大字节数。
const MAX_MEDIA_ID_BYTES: usize = 128;
/// 过滤表达式最大字符数。
const MAX_FILTER_CHARS: usize = 128;
/// 保存路径最大字节数。
const MAX_SAVE_PATH_BYTES: usize = 1_024;
/// 错误摘要最大字符数。
const MAX_ERROR_CHARS: usize = 512;

/// 订阅状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    /// 活跃（参与调度）。
    Active,
    /// 已暂停。
    Paused,
    /// 已完成（电影已推种、剧集已覆盖全部集数或媒体库已存在）。
    Completed,
}

impl SubscriptionStatus {
    /// 全部取值。
    pub const ALL: [Self; 3] = [Self::Active, Self::Paused, Self::Completed];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Completed => "completed",
        }
    }
}

impl fmt::Display for SubscriptionStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SubscriptionStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.as_str() == value)
            .ok_or_else(|| format!("unknown subscription status: {value}"))
    }
}

/// 订阅记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 所属用户主键。
    pub user_id: i64,
    /// 媒体标题。
    pub title: String,
    /// 媒体类型（`movie` / `tv`）。
    pub media_type: MediaType,
    /// 媒体数据源（`tmdb` / `douban`）。
    pub media_source: String,
    /// 数据源原生 ID。
    pub media_id: String,
    /// 年份。
    pub year: Option<i64>,
    /// 季号（电影为 `None`）。
    pub season: Option<i64>,
    /// 集数偏移（`-2000..=2000`）；用于把发布标题里的绝对集数换算为逻辑集数。
    pub episode_offset: i64,
    /// 可选总集数（用于判断剧集自动完结）。
    pub total_episodes: Option<i64>,
    /// 已下载集数（去重、升序）。
    pub downloaded_episodes: Vec<u32>,
    /// 画质过滤表达式（可选）。
    pub quality_filter: Option<String>,
    /// 分辨率过滤表达式（可选）。
    pub resolution_filter: Option<String>,
    /// 限定站点 ID（空表示全部启用站点）。
    pub site_ids: Vec<i64>,
    /// 指定下载器（`None` 使用默认启用下载器）。
    pub downloader_id: Option<i64>,
    /// 保存路径。
    pub save_path: Option<String>,
    /// 绑定的资源优先级方案（`None` 使用全局默认方案）。
    pub priority_profile_id: Option<i64>,
    /// 当前状态。
    pub status: SubscriptionStatus,
    /// 检查间隔（秒，300..=604800）。
    pub check_interval_secs: i64,
    /// 上次检查时间（Unix 秒）。
    pub last_checked_at: Option<i64>,
    /// 下次检查时间（Unix 秒）。
    pub next_check_at: i64,
    /// 上次检查的安全错误摘要。
    pub last_error: Option<String>,
    /// 连续检查失败次数（成功后清零）。
    pub consecutive_failures: i64,
    /// 下一次允许重试的时间（指数退避；成功或手动重置后为 `None`）。
    pub next_retry_at: Option<i64>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建订阅所需的字段集合。
#[derive(Debug, Clone)]
pub struct NewSubscription {
    /// 所属用户。
    pub user_id: i64,
    /// 媒体标题。
    pub title: String,
    /// 媒体类型（仅 `movie` / `tv`）。
    pub media_type: MediaType,
    /// 媒体数据源（`tmdb` / `douban`）。
    pub media_source: String,
    /// 数据源原生 ID。
    pub media_id: String,
    /// 年份。
    pub year: Option<i64>,
    /// 季号。
    pub season: Option<i64>,
    /// 集数偏移（默认 0，范围 `-2000..=2000`）。
    pub episode_offset: i64,
    /// 可选总集数。
    pub total_episodes: Option<i64>,
    /// 已下载集数。
    pub downloaded_episodes: Vec<u32>,
    /// 画质过滤表达式。
    pub quality_filter: Option<String>,
    /// 分辨率过滤表达式。
    pub resolution_filter: Option<String>,
    /// 限定站点 ID。
    pub site_ids: Vec<i64>,
    /// 指定下载器。
    pub downloader_id: Option<i64>,
    /// 保存路径。
    pub save_path: Option<String>,
    /// 绑定的资源优先级方案（`None` 使用全局默认方案）。
    pub priority_profile_id: Option<i64>,
    /// 初始状态。
    pub status: SubscriptionStatus,
    /// 检查间隔（秒）。
    pub check_interval_secs: i64,
    /// 下次检查时间；`None` 使用当前时间。
    pub next_check_at: Option<i64>,
}

/// 订阅部分更新补丁。
///
/// 可空字段遵循 `None` = 保留、`Some(None)` = 清空、`Some(Some(v))` = 设置。
#[derive(Debug, Clone, Default)]
pub struct SubscriptionPatch {
    /// 新标题。
    pub title: Option<String>,
    /// 新媒体类型。
    pub media_type: Option<MediaType>,
    /// 新数据源。
    pub media_source: Option<String>,
    /// 新数据源原生 ID。
    pub media_id: Option<String>,
    /// 新年份。
    pub year: Option<Option<i64>>,
    /// 新季号。
    pub season: Option<Option<i64>>,
    /// 新集数偏移。
    pub episode_offset: Option<i64>,
    /// 新总集数。
    pub total_episodes: Option<Option<i64>>,
    /// 新已下载集数。
    pub downloaded_episodes: Option<Vec<u32>>,
    /// 新画质过滤。
    pub quality_filter: Option<Option<String>>,
    /// 新分辨率过滤。
    pub resolution_filter: Option<Option<String>>,
    /// 新站点 ID 列表。
    pub site_ids: Option<Vec<i64>>,
    /// 新下载器（或清空使用默认）。
    pub downloader_id: Option<Option<i64>>,
    /// 新保存路径。
    pub save_path: Option<Option<String>>,
    /// 新绑定的优先级方案（`None` 保留、`Some(None)` 清空、`Some(Some(id))` 设置）。
    pub priority_profile_id: Option<Option<i64>>,
    /// 新状态。
    pub status: Option<SubscriptionStatus>,
    /// 新检查间隔（秒）。
    pub check_interval_secs: Option<i64>,
    /// 新上次检查时间。
    pub last_checked_at: Option<Option<i64>>,
    /// 新下次检查时间。
    pub next_check_at: Option<i64>,
    /// 新错误摘要。
    pub last_error: Option<Option<String>>,
}

fn validate_title(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "subscription title must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(StorageError::InvalidData(format!(
            "subscription title exceeds {MAX_TITLE_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "subscription title must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_media_type(media_type: MediaType) -> Result<MediaType, StorageError> {
    match media_type {
        MediaType::Movie | MediaType::Tv => Ok(media_type),
        other => Err(StorageError::InvalidData(format!(
            "subscription media_type must be movie or tv, got {other}"
        ))),
    }
}

fn validate_media_source(raw: &str) -> Result<String, StorageError> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "tmdb" | "douban" => Ok(normalized),
        _ => Err(StorageError::InvalidData(
            "subscription media_source must be tmdb or douban".to_owned(),
        )),
    }
}

fn validate_media_id(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "subscription media_id must not be empty".to_owned(),
        ));
    }
    if trimmed.len() > MAX_MEDIA_ID_BYTES {
        return Err(StorageError::InvalidData(format!(
            "subscription media_id exceeds {MAX_MEDIA_ID_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "subscription media_id must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_year(year: Option<i64>) -> Result<Option<i64>, StorageError> {
    match year {
        None => Ok(None),
        Some(value) if (1888..=2200).contains(&value) => Ok(Some(value)),
        Some(_) => Err(StorageError::InvalidData(
            "subscription year must be between 1888 and 2200".to_owned(),
        )),
    }
}

fn validate_season(
    media_type: MediaType,
    season: Option<i64>,
) -> Result<Option<i64>, StorageError> {
    match (media_type, season) {
        (MediaType::Movie, Some(_)) => Err(StorageError::InvalidData(
            "movie subscription must not specify a season".to_owned(),
        )),
        (MediaType::Tv, Some(value)) if !(0..=10_000).contains(&value) => Err(
            StorageError::InvalidData("subscription season must be between 0 and 10000".to_owned()),
        ),
        (_, value) => Ok(value),
    }
}

fn validate_episode_offset(value: i64) -> Result<i64, StorageError> {
    if !(-MAX_EPISODE_OFFSET..=MAX_EPISODE_OFFSET).contains(&value) {
        return Err(StorageError::InvalidData(format!(
            "subscription episode_offset must be between -{MAX_EPISODE_OFFSET} and {MAX_EPISODE_OFFSET}"
        )));
    }
    Ok(value)
}

fn validate_total_episodes(total: Option<i64>) -> Result<Option<i64>, StorageError> {
    match total {
        None => Ok(None),
        Some(value) if (1..=MAX_TOTAL_EPISODES).contains(&value) => Ok(Some(value)),
        Some(_) => Err(StorageError::InvalidData(format!(
            "subscription total_episodes must be between 1 and {MAX_TOTAL_EPISODES}"
        ))),
    }
}

fn validate_episodes(episodes: &[u32]) -> Result<Vec<u32>, StorageError> {
    if episodes.len() > MAX_DOWNLOADED_EPISODES {
        return Err(StorageError::InvalidData(format!(
            "downloaded_episodes exceeds {MAX_DOWNLOADED_EPISODES} entries"
        )));
    }
    let mut normalized = Vec::with_capacity(episodes.len());
    for episode in episodes {
        let value = i64::from(*episode);
        if !(1..=MAX_EPISODE_NUMBER).contains(&value) {
            return Err(StorageError::InvalidData(format!(
                "episode number must be between 1 and {MAX_EPISODE_NUMBER}"
            )));
        }
        normalized.push(*episode);
    }
    normalized.sort_unstable();
    normalized.dedup();
    Ok(normalized)
}

fn validate_filter(raw: Option<&str>, field: &str) -> Result<Option<String>, StorageError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_FILTER_CHARS {
        return Err(StorageError::InvalidData(format!(
            "subscription {field} exceeds {MAX_FILTER_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(format!(
            "subscription {field} must not contain control characters"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_site_ids(site_ids: &[i64]) -> Result<Vec<i64>, StorageError> {
    if site_ids.len() > MAX_SUBSCRIPTION_SITE_IDS {
        return Err(StorageError::InvalidData(format!(
            "subscription site_ids exceeds {MAX_SUBSCRIPTION_SITE_IDS} entries"
        )));
    }
    let mut normalized = Vec::with_capacity(site_ids.len());
    for id in site_ids {
        if *id <= 0 {
            return Err(StorageError::InvalidData(
                "subscription site_ids must be positive integers".to_owned(),
            ));
        }
        normalized.push(*id);
    }
    normalized.sort_unstable();
    normalized.dedup();
    Ok(normalized)
}

fn validate_save_path(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_SAVE_PATH_BYTES {
        return Err(StorageError::InvalidData(format!(
            "subscription save_path exceeds {MAX_SAVE_PATH_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "subscription save_path must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_priority_profile_id(value: Option<i64>) -> Result<Option<i64>, StorageError> {
    match value {
        None => Ok(None),
        Some(id) if id > 0 => Ok(Some(id)),
        Some(_) => Err(StorageError::InvalidData(
            "subscription priority_profile_id must be a positive integer".to_owned(),
        )),
    }
}

async fn ensure_priority_profile_exists(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    priority_profile_id: Option<i64>,
) -> Result<(), StorageError> {
    let Some(id) = priority_profile_id else {
        return Ok(());
    };
    let exists: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM priority_profiles WHERE id = ?)")
            .bind(id)
            .fetch_one(&mut **transaction)
            .await?;
    if exists == 0 {
        return Err(StorageError::InvalidData(
            "priority_profile_id does not exist".to_owned(),
        ));
    }
    Ok(())
}

fn validate_interval(value: i64) -> Result<i64, StorageError> {
    if !(MIN_CHECK_INTERVAL_SECS..=MAX_CHECK_INTERVAL_SECS).contains(&value) {
        return Err(StorageError::InvalidData(format!(
            "check_interval_secs must be between {MIN_CHECK_INTERVAL_SECS} and {MAX_CHECK_INTERVAL_SECS}"
        )));
    }
    Ok(value)
}

/// 指数退避：60s、120s、240s、...，上限 3600s。
fn failure_backoff_secs(failures: i64) -> i64 {
    let exponent = u32::try_from(failures.saturating_sub(1).clamp(0, 10)).unwrap_or(0);
    let factor = 1_i64.checked_shl(exponent).unwrap_or(1024);
    60_i64.saturating_mul(factor).min(3_600)
}

fn sanitize_error(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_ERROR_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn encode_episodes(episodes: &[u32]) -> Result<String, StorageError> {
    serde_json::to_string(episodes)
        .map_err(|error| StorageError::InvalidData(format!("invalid episodes JSON: {error}")))
}

fn encode_site_ids(site_ids: &[i64]) -> Result<String, StorageError> {
    serde_json::to_string(site_ids)
        .map_err(|error| StorageError::InvalidData(format!("invalid site_ids JSON: {error}")))
}

fn decode_episodes(raw: &str) -> Result<Vec<u32>, StorageError> {
    let parsed: Vec<u32> = serde_json::from_str(raw).map_err(|error| {
        StorageError::InvalidData(format!(
            "invalid subscriptions.downloaded_episodes_json: {error}"
        ))
    })?;
    validate_episodes(&parsed)
}

fn decode_site_ids(raw: &str) -> Result<Vec<i64>, StorageError> {
    let parsed: Vec<i64> = serde_json::from_str(raw).map_err(|error| {
        StorageError::InvalidData(format!("invalid subscriptions.site_ids_json: {error}"))
    })?;
    validate_site_ids(&parsed)
}

/// 订阅仓储，对应 `subscriptions` 表。
#[derive(Debug, Clone)]
pub struct SubscriptionRepo {
    pools: DbPools,
}

impl SubscriptionRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 创建订阅；同一用户对同一媒体的活跃/暂停项冲突时返回 [`StorageError::Conflict`]。
    pub async fn create(
        &self,
        subscription: &NewSubscription,
    ) -> Result<SubscriptionRecord, StorageError> {
        let title = validate_title(&subscription.title)?;
        let media_type = validate_media_type(subscription.media_type)?;
        let media_source = validate_media_source(&subscription.media_source)?;
        let media_id = validate_media_id(&subscription.media_id)?;
        let year = validate_year(subscription.year)?;
        let season = validate_season(media_type, subscription.season)?;
        let episode_offset = validate_episode_offset(subscription.episode_offset)?;
        let total_episodes = validate_total_episodes(subscription.total_episodes)?;
        let downloaded_episodes = validate_episodes(&subscription.downloaded_episodes)?;
        let quality_filter =
            validate_filter(subscription.quality_filter.as_deref(), "quality_filter")?;
        let resolution_filter = validate_filter(
            subscription.resolution_filter.as_deref(),
            "resolution_filter",
        )?;
        let site_ids = validate_site_ids(&subscription.site_ids)?;
        let save_path = validate_save_path(subscription.save_path.as_deref())?;
        let priority_profile_id = validate_priority_profile_id(subscription.priority_profile_id)?;
        let check_interval_secs = validate_interval(subscription.check_interval_secs)?;
        let now = unix_now();
        let next_check_at = subscription.next_check_at.unwrap_or(now);
        let downloaded_json = encode_episodes(&downloaded_episodes)?;
        let site_ids_json = encode_site_ids(&site_ids)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        ensure_priority_profile_exists(&mut transaction, priority_profile_id).await?;
        let duplicate: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM subscriptions \
             WHERE user_id = ? AND media_source = ? AND media_id = ? \
               AND COALESCE(season, -1) = COALESCE(?, -1) AND status <> 'completed')",
        )
        .bind(subscription.user_id)
        .bind(&media_source)
        .bind(&media_id)
        .bind(season)
        .fetch_one(&mut *transaction)
        .await?;
        if duplicate != 0 {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(
                "active subscription already exists for this media".to_owned(),
            ));
        }
        let result = sqlx::query(
            "INSERT INTO subscriptions (user_id, title, media_type, media_source, media_id, year, \
             season, episode_offset, total_episodes, downloaded_episodes_json, quality_filter, \
             resolution_filter, site_ids_json, downloader_id, save_path, status, \
             check_interval_secs, last_checked_at, next_check_at, last_error, created_at, \
             updated_at, priority_profile_id, consecutive_failures, next_retry_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, NULL, ?, ?, ?, 0, NULL)",
        )
        .bind(subscription.user_id)
        .bind(&title)
        .bind(media_type.as_str())
        .bind(&media_source)
        .bind(&media_id)
        .bind(year)
        .bind(season)
        .bind(episode_offset)
        .bind(total_episodes)
        .bind(&downloaded_json)
        .bind(quality_filter.as_deref())
        .bind(resolution_filter.as_deref())
        .bind(&site_ids_json)
        .bind(subscription.downloader_id)
        .bind(save_path.as_deref())
        .bind(subscription.status.as_str())
        .bind(check_interval_secs)
        .bind(next_check_at)
        .bind(now)
        .bind(now)
        .bind(priority_profile_id)
        .execute(&mut *transaction)
        .await
        .map_err(map_conflict_error)?;
        let row_id = result.last_insert_rowid();
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = subscription_from_row(&row)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 按主键查询订阅。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<SubscriptionRecord>, StorageError> {
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(subscription_from_row).transpose()
    }

    /// 原子地部分更新订阅。
    ///
    /// `owner = Some(user_id)` 时仅在记录属于该用户时更新（`WHERE id = ? AND user_id = ?`），
    /// 防止权限检查后的 TOCTOU；`owner = None` 表示超级管理员全权操作。
    pub async fn update(
        &self,
        id: i64,
        owner: Option<i64>,
        patch: &SubscriptionPatch,
    ) -> Result<Option<SubscriptionRecord>, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = match owner {
            Some(_) => format!(
                "SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ? AND user_id = ?"
            ),
            None => format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?"),
        };
        let mut query = sqlx::query(&sql).bind(id);
        if let Some(user_id) = owner {
            query = query.bind(user_id);
        }
        let row = query.fetch_optional(&mut *transaction).await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let existing = subscription_from_row(&row)?;
        let existing_updated_at = existing.updated_at;
        let merged = merge_patch(existing, patch)?;
        ensure_priority_profile_exists(&mut transaction, merged.priority_profile_id).await?;
        if merged.status != SubscriptionStatus::Completed {
            let duplicate: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM subscriptions \
                 WHERE id <> ? AND user_id = ? AND media_source = ? AND media_id = ? \
                   AND COALESCE(season, -1) = COALESCE(?, -1) AND status <> 'completed')",
            )
            .bind(id)
            .bind(merged.user_id)
            .bind(&merged.media_source)
            .bind(&merged.media_id)
            .bind(merged.season)
            .fetch_one(&mut *transaction)
            .await?;
            if duplicate != 0 {
                transaction.rollback().await?;
                return Err(StorageError::Conflict(
                    "active subscription already exists for this media".to_owned(),
                ));
            }
        }
        let downloaded_json = encode_episodes(&merged.downloaded_episodes)?;
        let site_ids_json = encode_site_ids(&merged.site_ids)?;
        let next_updated = unix_now().max(existing_updated_at.saturating_add(1));
        let result = sqlx::query(
            "UPDATE subscriptions SET \
                title = ?, media_type = ?, media_source = ?, media_id = ?, year = ?, season = ?, \
                episode_offset = ?, total_episodes = ?, downloaded_episodes_json = ?, \
                quality_filter = ?, resolution_filter = ?, site_ids_json = ?, downloader_id = ?, \
                save_path = ?, status = ?, check_interval_secs = ?, last_checked_at = ?, \
                next_check_at = ?, last_error = ?, updated_at = ?, priority_profile_id = ? \
             WHERE id = ?",
        )
        .bind(&merged.title)
        .bind(merged.media_type.as_str())
        .bind(&merged.media_source)
        .bind(&merged.media_id)
        .bind(merged.year)
        .bind(merged.season)
        .bind(merged.episode_offset)
        .bind(merged.total_episodes)
        .bind(&downloaded_json)
        .bind(merged.quality_filter.as_deref())
        .bind(merged.resolution_filter.as_deref())
        .bind(&site_ids_json)
        .bind(merged.downloader_id)
        .bind(merged.save_path.as_deref())
        .bind(merged.status.as_str())
        .bind(merged.check_interval_secs)
        .bind(merged.last_checked_at)
        .bind(merged.next_check_at)
        .bind(merged.last_error.as_deref())
        .bind(next_updated)
        .bind(merged.priority_profile_id)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(map_conflict_error)?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => subscription_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按主键删除订阅。
    ///
    /// `owner = Some(user_id)` 时仅删除属于该用户的记录；`None` 表示超级管理员全权。
    pub async fn delete(&self, id: i64, owner: Option<i64>) -> Result<bool, StorageError> {
        let result = match owner {
            Some(user_id) => {
                sqlx::query("DELETE FROM subscriptions WHERE id = ? AND user_id = ?")
                    .bind(id)
                    .bind(user_id)
                    .execute(self.pools.write())
                    .await?
            }
            None => {
                sqlx::query("DELETE FROM subscriptions WHERE id = ?")
                    .bind(id)
                    .execute(self.pools.write())
                    .await?
            }
        };
        Ok(result.rows_affected() > 0)
    }

    /// 1-based 分页返回订阅与总数。
    ///
    /// `user_id = Some(id)` 仅返回该用户的订阅；`None` 表示全量（超级管理员）。
    pub async fn list_page(
        &self,
        user_id: Option<i64>,
        status: Option<SubscriptionStatus>,
        media_type: Option<MediaType>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<SubscriptionRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let status_raw = status.map(SubscriptionStatus::as_str);
        let media_type_raw = media_type.map(MediaType::as_str);
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM subscriptions \
             WHERE (? IS NULL OR user_id = ?) AND (? IS NULL OR status = ?) \
               AND (? IS NULL OR media_type = ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(status_raw)
        .bind(status_raw)
        .bind(media_type_raw)
        .bind(media_type_raw)
        .fetch_one(self.pools.read())
        .await?;
        let sql = format!(
            "SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions \
             WHERE (? IS NULL OR user_id = ?) AND (? IS NULL OR status = ?) \
               AND (? IS NULL OR media_type = ?) \
             ORDER BY id DESC LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(&sql)
            .bind(user_id)
            .bind(user_id)
            .bind(status_raw)
            .bind(status_raw)
            .bind(media_type_raw)
            .bind(media_type_raw)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let items = rows
            .iter()
            .map(subscription_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回最多 `limit`（钳制 1..=64）条到期的活跃订阅，按 `next_check_at` 升序。
    ///
    /// 只返回所有者仍处于启用状态的订阅：停用用户的订阅不占用调度批次。
    pub async fn list_due(
        &self,
        now: i64,
        limit: u32,
    ) -> Result<Vec<SubscriptionRecord>, StorageError> {
        let limit = i64::from(limit.clamp(1, 64));
        let sql = "SELECT s.* FROM subscriptions s \
             INNER JOIN users u ON u.id = s.user_id \
             WHERE s.status = 'active' AND u.is_active = 1 AND s.next_check_at <= ? \
             ORDER BY s.next_check_at ASC, s.id ASC LIMIT ?";
        let rows = sqlx::query(sql)
            .bind(now)
            .bind(limit)
            .fetch_all(self.pools.read())
            .await?;
        rows.iter().map(subscription_from_row).collect()
    }

    /// 原子更新一次检查的结果状态（CAS）。
    ///
    /// 仅当订阅仍存在、所有者匹配、状态仍为 `active` 且 `updated_at` 未被其它
    /// 操作改变时才写入；否则返回 `Ok(None)`，调用方不得覆盖用户的 pause/PATCH/delete。
    pub async fn update_check_state(
        &self,
        id: i64,
        user_id: i64,
        expected_updated_at: i64,
        update: &CheckStateUpdate<'_>,
    ) -> Result<Option<SubscriptionRecord>, StorageError> {
        let episodes = validate_episodes(update.downloaded_episodes)?;
        let episodes_json = encode_episodes(&episodes)?;
        let error = sanitize_error(update.last_error);
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing_sql = format!(
            "SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ? AND user_id = ?"
        );
        let existing_row = sqlx::query(&existing_sql)
            .bind(id)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(existing_row) = existing_row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let existing = subscription_from_row(&existing_row)?;
        if existing.status != SubscriptionStatus::Active
            || existing.updated_at != expected_updated_at
        {
            transaction.rollback().await?;
            return Ok(None);
        }
        let next_updated = unix_now().max(existing.updated_at.saturating_add(1));
        let result = sqlx::query(
            "UPDATE subscriptions SET downloaded_episodes_json = ?, status = ?, last_checked_at = ?, \
             next_check_at = ?, last_error = ?, consecutive_failures = ?, next_retry_at = ?, \
             updated_at = ? \
             WHERE id = ? AND user_id = ? AND status = 'active' AND updated_at = ?",
        )
        .bind(&episodes_json)
        .bind(update.status.as_str())
        .bind(update.last_checked_at)
        .bind(update.next_check_at)
        .bind(error.as_deref())
        .bind(update.consecutive_failures)
        .bind(update.next_retry_at)
        .bind(next_updated)
        .bind(id)
        .bind(user_id)
        .bind(expected_updated_at)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => subscription_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 手动重置退避状态：清零连续失败计数、清除下次重试时间并立即进入调度窗口。
    ///
    /// 仅在订阅存在且属于 `owner`（`None` 表示超管）时生效；不改变 `status`，
    /// 因此已完成/暂停订阅仍需通过 `resume` 或状态检查处理。
    pub async fn reset_backoff(
        &self,
        id: i64,
        owner: Option<i64>,
    ) -> Result<Option<SubscriptionRecord>, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = match owner {
            Some(_) => format!(
                "SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ? AND user_id = ?"
            ),
            None => format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?"),
        };
        let mut query = sqlx::query(&sql).bind(id);
        if let Some(user_id) = owner {
            query = query.bind(user_id);
        }
        let row = query.fetch_optional(&mut *transaction).await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let existing = subscription_from_row(&row)?;
        if existing.status == SubscriptionStatus::Completed {
            transaction.rollback().await?;
            return Ok(Some(existing));
        }
        let now = unix_now();
        let next_updated = now.max(existing.updated_at.saturating_add(1));
        let result = sqlx::query(
            "UPDATE subscriptions SET consecutive_failures = 0, next_retry_at = NULL, \
             next_check_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(next_updated)
        .bind(id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => subscription_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 记录一次订阅检查失败并施加指数退避（CAS：仅当仍为 `active` 且
    /// `updated_at` 未被其它操作改变时写入）。
    ///
    /// 退避序列为 `60s -> 120s -> 240s -> ...`，上限 3600 秒；连续失败达到
    /// `max_failures` 后转为 `paused` 终态等待管理员手动 `resume`。返回更新后的
    /// 记录；CAS 失败返回 `Ok(None)`，绝不覆盖用户 pause/PATCH/delete。
    pub async fn record_check_failure(
        &self,
        id: i64,
        user_id: i64,
        expected_updated_at: i64,
        error: &str,
        max_failures: i64,
        now: i64,
    ) -> Result<Option<SubscriptionRecord>, StorageError> {
        let max_failures = max_failures.clamp(1, 100);
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing_sql = format!(
            "SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ? AND user_id = ?"
        );
        let existing_row = sqlx::query(&existing_sql)
            .bind(id)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(existing_row) = existing_row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let existing = subscription_from_row(&existing_row)?;
        if existing.status != SubscriptionStatus::Active
            || existing.updated_at != expected_updated_at
        {
            transaction.rollback().await?;
            return Ok(None);
        }
        let failures = existing.consecutive_failures.saturating_add(1).max(1);
        let delay = failure_backoff_secs(failures);
        let next_retry_at = now.saturating_add(delay);
        let status = if failures >= max_failures {
            SubscriptionStatus::Paused
        } else {
            SubscriptionStatus::Active
        };
        let base_error = sanitize_error(Some(error)).unwrap_or_else(|| "check_failed".to_owned());
        let last_error = if failures >= max_failures {
            let suffix = "; max_consecutive_failures";
            let budget = MAX_ERROR_CHARS.saturating_sub(suffix.chars().count());
            let prefix: String = base_error.chars().take(budget).collect();
            format!("{prefix}{suffix}")
        } else {
            base_error
        };
        let next_updated = now.max(existing.updated_at.saturating_add(1));
        let result = sqlx::query(
            "UPDATE subscriptions SET consecutive_failures = ?, next_retry_at = ?, \
             next_check_at = ?, status = ?, last_error = ?, last_checked_at = ?, updated_at = ? \
             WHERE id = ? AND user_id = ? AND status = 'active' AND updated_at = ?",
        )
        .bind(failures)
        .bind(next_retry_at)
        .bind(next_retry_at)
        .bind(status.as_str())
        .bind(&last_error)
        .bind(now)
        .bind(next_updated)
        .bind(id)
        .bind(user_id)
        .bind(expected_updated_at)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => subscription_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 暂停订阅（幂等；`Completed` 为不可逆终态，返回 [`StorageError::Conflict`]）。
    pub async fn pause(
        &self,
        id: i64,
        owner: Option<i64>,
    ) -> Result<Option<SubscriptionRecord>, StorageError> {
        self.update(
            id,
            owner,
            &SubscriptionPatch {
                status: Some(SubscriptionStatus::Paused),
                ..SubscriptionPatch::default()
            },
        )
        .await
    }

    /// 恢复已暂停的订阅并立即进入调度窗口；已完成订阅为不可逆终态，返回 `Conflict`。
    pub async fn resume(
        &self,
        id: i64,
        owner: Option<i64>,
    ) -> Result<Option<SubscriptionRecord>, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = match owner {
            Some(_) => format!(
                "SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ? AND user_id = ?"
            ),
            None => format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?"),
        };
        let mut query = sqlx::query(&sql).bind(id);
        if let Some(user_id) = owner {
            query = query.bind(user_id);
        }
        let row = query.fetch_optional(&mut *transaction).await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let existing = subscription_from_row(&row)?;
        if existing.status == SubscriptionStatus::Completed {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(
                "completed subscription cannot be resumed".to_owned(),
            ));
        }
        let now = unix_now();
        let next_updated = now.max(existing.updated_at.saturating_add(1));
        let result = sqlx::query(
            "UPDATE subscriptions SET status = 'active', next_check_at = ?, \
             consecutive_failures = 0, next_retry_at = NULL, updated_at = ? \
             WHERE id = ? AND (? IS NULL OR user_id = ?) AND status <> 'completed'",
        )
        .bind(now)
        .bind(next_updated)
        .bind(id)
        .bind(owner)
        .bind(owner)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SUBSCRIPTION_COLUMNS} FROM subscriptions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => subscription_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }
}

/// 一次检查结果的 CAS 更新内容。
#[derive(Debug, Clone, Copy)]
pub struct CheckStateUpdate<'a> {
    /// 新的已下载集数。
    pub downloaded_episodes: &'a [u32],
    /// 新状态。
    pub status: SubscriptionStatus,
    /// 本次检查时间。
    pub last_checked_at: i64,
    /// 下次检查时间。
    pub next_check_at: i64,
    /// 安全错误摘要。
    pub last_error: Option<&'a str>,
    /// 连续失败次数。
    pub consecutive_failures: i64,
    /// 下一次重试时间（指数退避）。
    pub next_retry_at: Option<i64>,
}

fn merge_patch(
    existing: SubscriptionRecord,
    patch: &SubscriptionPatch,
) -> Result<SubscriptionRecord, StorageError> {
    let title = match &patch.title {
        Some(raw) => validate_title(raw)?,
        None => existing.title,
    };
    let media_type = match patch.media_type {
        Some(value) => validate_media_type(value)?,
        None => existing.media_type,
    };
    let media_source = match &patch.media_source {
        Some(raw) => validate_media_source(raw)?,
        None => existing.media_source,
    };
    let media_id = match &patch.media_id {
        Some(raw) => validate_media_id(raw)?,
        None => existing.media_id,
    };
    let year = match patch.year {
        Some(value) => validate_year(value)?,
        None => existing.year,
    };
    let season = match patch.season {
        Some(value) => validate_season(media_type, value)?,
        None => validate_season(media_type, existing.season)?,
    };
    let episode_offset = match patch.episode_offset {
        Some(value) => validate_episode_offset(value)?,
        None => existing.episode_offset,
    };
    let total_episodes = match patch.total_episodes {
        Some(value) => validate_total_episodes(value)?,
        None => existing.total_episodes,
    };
    let downloaded_episodes = match &patch.downloaded_episodes {
        Some(value) => validate_episodes(value)?,
        None => existing.downloaded_episodes,
    };
    let quality_filter = match &patch.quality_filter {
        Some(value) => validate_filter(value.as_deref(), "quality_filter")?,
        None => existing.quality_filter,
    };
    let resolution_filter = match &patch.resolution_filter {
        Some(value) => validate_filter(value.as_deref(), "resolution_filter")?,
        None => existing.resolution_filter,
    };
    let site_ids = match &patch.site_ids {
        Some(value) => validate_site_ids(value)?,
        None => existing.site_ids,
    };
    let downloader_id = match patch.downloader_id {
        Some(value) => value,
        None => existing.downloader_id,
    };
    let save_path = match &patch.save_path {
        Some(value) => validate_save_path(value.as_deref())?,
        None => existing.save_path,
    };
    let priority_profile_id = match patch.priority_profile_id {
        Some(value) => validate_priority_profile_id(value)?,
        None => existing.priority_profile_id,
    };
    let status = patch.status.unwrap_or(existing.status);
    if existing.status == SubscriptionStatus::Completed && status != SubscriptionStatus::Completed {
        return Err(StorageError::Conflict(
            "completed subscription is terminal and cannot change status".to_owned(),
        ));
    }
    let check_interval_secs = match patch.check_interval_secs {
        Some(value) => validate_interval(value)?,
        None => existing.check_interval_secs,
    };
    let last_checked_at = match patch.last_checked_at {
        Some(value) => value,
        None => existing.last_checked_at,
    };
    let next_check_at = patch.next_check_at.unwrap_or(existing.next_check_at);
    let last_error = match &patch.last_error {
        Some(value) => sanitize_error(value.as_deref()),
        None => existing.last_error,
    };
    Ok(SubscriptionRecord {
        id: existing.id,
        user_id: existing.user_id,
        title,
        media_type,
        media_source,
        media_id,
        year,
        season,
        episode_offset,
        total_episodes,
        downloaded_episodes,
        quality_filter,
        resolution_filter,
        site_ids,
        downloader_id,
        save_path,
        priority_profile_id,
        status,
        check_interval_secs,
        last_checked_at,
        next_check_at,
        last_error,
        consecutive_failures: existing.consecutive_failures,
        next_retry_at: existing.next_retry_at,
        created_at: existing.created_at,
        updated_at: existing.updated_at,
    })
}

fn map_conflict_error(error: sqlx::Error) -> StorageError {
    if matches!(&error, sqlx::Error::Database(database_error) if database_error.is_unique_violation())
    {
        StorageError::Conflict("active subscription already exists for this media".to_owned())
    } else {
        StorageError::Database(error)
    }
}

fn subscription_from_row(row: &SqliteRow) -> Result<SubscriptionRecord, StorageError> {
    let media_type_raw: String = row.try_get("media_type")?;
    let media_type =
        validate_media_type(media_type_raw.parse::<MediaType>().map_err(|error| {
            StorageError::InvalidData(format!("invalid subscriptions.media_type: {error}"))
        })?)?;
    let status_raw: String = row.try_get("status")?;
    let status = status_raw.parse::<SubscriptionStatus>().map_err(|error| {
        StorageError::InvalidData(format!("invalid subscriptions.status: {error}"))
    })?;
    let episodes_json: String = row.try_get("downloaded_episodes_json")?;
    let site_ids_json: String = row.try_get("site_ids_json")?;
    Ok(SubscriptionRecord {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        title: row.try_get("title")?,
        media_type,
        media_source: row.try_get("media_source")?,
        media_id: row.try_get("media_id")?,
        year: row.try_get("year")?,
        season: row.try_get("season")?,
        episode_offset: row.try_get("episode_offset")?,
        total_episodes: row.try_get("total_episodes")?,
        downloaded_episodes: decode_episodes(&episodes_json)?,
        quality_filter: row.try_get("quality_filter")?,
        resolution_filter: row.try_get("resolution_filter")?,
        site_ids: decode_site_ids(&site_ids_json)?,
        downloader_id: row.try_get("downloader_id")?,
        save_path: row.try_get("save_path")?,
        priority_profile_id: row.try_get("priority_profile_id")?,
        status,
        check_interval_secs: row.try_get("check_interval_secs")?,
        last_checked_at: row.try_get("last_checked_at")?,
        next_check_at: row.try_get("next_check_at")?,
        last_error: row.try_get("last_error")?,
        consecutive_failures: row.try_get("consecutive_failures")?,
        next_retry_at: row.try_get("next_retry_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}
