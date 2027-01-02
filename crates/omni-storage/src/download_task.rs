//! 下载任务仓储：任务去重键为 `(downloader_id, info_hash)`。
//!
//! 首次写入者拥有任务（`user_id` 与 `created_at` 在后续 upsert 中保持不变）；
//! 下载器或用户删除时任务级联删除，站点删除时仅 `site_id` 置空。

use std::fmt;
use std::str::FromStr;

use omni_core::MediaType;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::downloader::encode_tags;
use crate::error::StorageError;

const TASK_COLUMNS: &str = "id, downloader_id, user_id, info_hash, alternate_hash, title, site_id, \
    site_name, media_type, media_source, media_id, season, episodes, save_path, category, tags, \
    size_bytes, status, created_at, updated_at";

/// 下载任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    /// 已入队，等待下载器接收。
    Queued,
    /// 下载中。
    Downloading,
    /// 已暂停。
    Paused,
    /// 下载完成并做种中。
    Seeding,
    /// 已完成。
    Completed,
    /// 失败。
    Failed,
    /// 已删除（保留记录）。
    Deleted,
}

impl DownloadStatus {
    /// 全部取值。
    pub const ALL: [Self; 7] = [
        Self::Queued,
        Self::Downloading,
        Self::Paused,
        Self::Seeding,
        Self::Completed,
        Self::Failed,
        Self::Deleted,
    ];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Seeding => "seeding",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Deleted => "deleted",
        }
    }
}

impl fmt::Display for DownloadStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DownloadStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.as_str() == value)
            .ok_or_else(|| format!("unknown download status: {value}"))
    }
}

/// 下载任务记录。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DownloadTaskRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 所属下载器主键。
    pub downloader_id: i64,
    /// 首次创建任务的用户主键（后续 upsert 不改变）。
    pub user_id: i64,
    /// 规范小写 40/64 位十六进制 info hash。
    pub info_hash: String,
    /// 迁移前旧 info hash（内部别名，不对外序列化）。
    #[serde(skip_serializing)]
    pub alternate_hash: Option<String>,
    /// 种子标题。
    pub title: String,
    /// 来源站点主键；站点删除后置空。
    pub site_id: Option<i64>,
    /// 来源站点名称快照。
    pub site_name: Option<String>,
    /// 媒体类型。
    pub media_type: MediaType,
    /// 媒体来源（`tmdb` / `douban`）。
    pub media_source: Option<String>,
    /// 来源媒体主键。
    pub media_id: Option<String>,
    /// 季号。
    pub season: Option<i64>,
    /// 集数描述。
    pub episodes: Option<String>,
    /// 保存路径。
    pub save_path: Option<String>,
    /// 分类。
    pub category: Option<String>,
    /// 标签集合。
    pub tags: Vec<String>,
    /// 种子总字节数。
    pub size_bytes: i64,
    /// 当前状态。
    pub status: DownloadStatus,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建或更新下载任务所需的字段集合。
#[derive(Debug, Clone, PartialEq)]
pub struct NewDownloadTask {
    /// 所属下载器主键。
    pub downloader_id: i64,
    /// 首次创建任务的用户主键。
    pub user_id: i64,
    /// 规范小写 40/64 位十六进制 info hash。
    pub info_hash: String,
    /// 另一侧 hash（混合种子 v1/v2 别名）。
    pub alternate_hash: Option<String>,
    /// 种子标题。
    pub title: String,
    /// 来源站点主键。
    pub site_id: Option<i64>,
    /// 来源站点名称快照。
    pub site_name: Option<String>,
    /// 媒体类型。
    pub media_type: MediaType,
    /// 媒体来源（`tmdb` / `douban`）。
    pub media_source: Option<String>,
    /// 来源媒体主键。
    pub media_id: Option<String>,
    /// 季号。
    pub season: Option<i64>,
    /// 集数描述。
    pub episodes: Option<String>,
    /// 保存路径。
    pub save_path: Option<String>,
    /// 分类。
    pub category: Option<String>,
    /// 标签集合。
    pub tags: Vec<String>,
    /// 种子总字节数。
    pub size_bytes: i64,
    /// 当前状态。
    pub status: DownloadStatus,
}

/// 下载任务部分更新补丁。
///
/// 可空字段遵循 `None` = 保留、`Some(None)` = 清空、`Some(Some(v))` = 设置；
/// 其余字段 `None` = 保留、`Some(v)` = 设置。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadTaskPatch {
    /// 新标题。
    pub title: Option<String>,
    /// 新来源站点主键或显式清空。
    pub site_id: Option<Option<i64>>,
    /// 新来源站点名称或显式清空。
    pub site_name: Option<Option<String>>,
    /// 新媒体类型。
    pub media_type: Option<MediaType>,
    /// 新媒体来源或显式清空。
    pub media_source: Option<Option<String>>,
    /// 新媒体主键或显式清空。
    pub media_id: Option<Option<String>>,
    /// 新季号或显式清空。
    pub season: Option<Option<i64>>,
    /// 新集数描述或显式清空。
    pub episodes: Option<Option<String>>,
    /// 新保存路径或显式清空。
    pub save_path: Option<Option<String>>,
    /// 新分类或显式清空。
    pub category: Option<Option<String>>,
    /// 新标签集合。
    pub tags: Option<Vec<String>>,
    /// 新种子总字节数。
    pub size_bytes: Option<i64>,
    /// 新状态。
    pub status: Option<DownloadStatus>,
}

/// 下载任务仓储，对应 `download_tasks` 表。
#[derive(Debug, Clone)]
pub struct DownloadTaskRepo {
    pools: DbPools,
}

/// 合并同一个种子的媒体信息：两边都带了而且不一样才算换了媒体，换了就全部照新的写；
/// 没换的话，新任务没带的沿用原来的。
fn merge_task_media<'a>(
    stored: &'a DownloadTaskRecord,
    task: &'a NewDownloadTask,
) -> (MediaType, Option<&'a str>, Option<&'a str>, Option<i64>) {
    let differs = |old: Option<&str>, new: Option<&str>| old.zip(new).is_some_and(|(a, b)| a != b);
    let (old_source, old_id) = (stored.media_source.as_deref(), stored.media_id.as_deref());
    let (source, id) = (task.media_source.as_deref(), task.media_id.as_deref());
    let type_differs = stored.media_type != task.media_type
        && ![stored.media_type, task.media_type].contains(&MediaType::Unknown);
    if type_differs || differs(old_source, source) || differs(old_id, id) {
        return (task.media_type, source, id, task.season);
    }
    let media_type = if task.media_type == MediaType::Unknown {
        stored.media_type
    } else {
        task.media_type
    };
    (
        media_type,
        source.or(old_source),
        id.or(old_id),
        task.season.or(stored.season),
    )
}

impl DownloadTaskRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 按 `(downloader_id, info_hash)` 幂等写入任务并返回落库后的记录。
    ///
    /// 冲突时仅允许同一用户更新内容字段与 `updated_at`；若任务属于其他用户，
    /// 返回 [`StorageError::Conflict`] 且**不执行任何写入**（`created_at` 始终保留）。
    pub async fn upsert(&self, task: &NewDownloadTask) -> Result<DownloadTaskRecord, StorageError> {
        self.upsert_owned(task, false).await
    }

    /// 原子 upsert：`allow_takeover = true` 时允许超级管理员显式接管其他用户的
    /// 同键任务（写入 `user_id`）；否则归属不同立即返回 [`StorageError::Conflict`]，
    /// 并在 `BEGIN IMMEDIATE` 事务内保证零写入与零元数据覆盖。
    pub async fn upsert_owned(
        &self,
        task: &NewDownloadTask,
        allow_takeover: bool,
    ) -> Result<DownloadTaskRecord, StorageError> {
        validate_info_hash(&task.info_hash)?;
        if let Some(alternate) = task.alternate_hash.as_deref() {
            validate_info_hash(alternate)?;
        }
        validate_media_source(task.media_source.as_deref())?;
        let tags = encode_tags(&task.tags)?;
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let select_sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE downloader_id = ? AND (info_hash = ? OR alternate_hash = ? \
             OR info_hash = ? OR alternate_hash = ?) \
             ORDER BY CASE WHEN info_hash = ? THEN 0 WHEN alternate_hash = ? THEN 1 ELSE 2 END, \
             id ASC LIMIT 1"
        );
        let existing = sqlx::query(&select_sql)
            .bind(task.downloader_id)
            .bind(&task.info_hash)
            .bind(&task.info_hash)
            .bind(task.alternate_hash.as_deref())
            .bind(task.alternate_hash.as_deref())
            .bind(&task.info_hash)
            .bind(&task.info_hash)
            .fetch_optional(&mut *transaction)
            .await?;
        let task_id = if let Some(row) = existing.as_ref() {
            let existing_record = task_from_row(row)?;
            if existing_record.user_id != task.user_id && !allow_takeover {
                transaction.rollback().await?;
                return Err(StorageError::Conflict(
                    "download task belongs to another user".to_owned(),
                ));
            }
            let (media_type, media_source, media_id, season) =
                merge_task_media(&existing_record, task);
            let candidate_alternate = if existing_record.alternate_hash.is_none() {
                let candidate = [
                    Some(task.info_hash.as_str()),
                    task.alternate_hash.as_deref(),
                ]
                .into_iter()
                .flatten()
                .find(|hash| !hashes_same_side(&existing_record.info_hash, hash));
                if let Some(hash) = candidate {
                    let occupied: Option<i64> = sqlx::query_scalar(
                        "SELECT id FROM download_tasks \
                         WHERE downloader_id = ? AND id != ? \
                         AND (info_hash = ? OR alternate_hash = ?) LIMIT 1",
                    )
                    .bind(task.downloader_id)
                    .bind(existing_record.id)
                    .bind(hash)
                    .bind(hash)
                    .fetch_optional(&mut *transaction)
                    .await?;
                    occupied.is_none().then_some(hash)
                } else {
                    None
                }
            } else {
                None
            };
            sqlx::query(
                "UPDATE download_tasks SET user_id = ?, title = ?, site_id = ?, site_name = ?, \
                 media_type = ?, media_source = ?, media_id = ?, season = ?, episodes = ?, \
                 save_path = ?, category = ?, tags = ?, size_bytes = ?, status = ?, \
                 alternate_hash = COALESCE(alternate_hash, ?), updated_at = ? WHERE id = ?",
            )
            .bind(task.user_id)
            .bind(&task.title)
            .bind(task.site_id)
            .bind(task.site_name.as_deref())
            .bind(media_type.as_str())
            .bind(media_source)
            .bind(media_id)
            .bind(season)
            .bind(task.episodes.as_deref())
            .bind(task.save_path.as_deref())
            .bind(task.category.as_deref())
            .bind(&tags)
            .bind(task.size_bytes)
            .bind(task.status.as_str())
            .bind(candidate_alternate)
            .bind(now)
            .bind(existing_record.id)
            .execute(&mut *transaction)
            .await?;
            existing_record.id
        } else {
            let insert_alternate = task
                .alternate_hash
                .as_deref()
                .filter(|hash| !hashes_same_side(&task.info_hash, hash));
            let inserted = sqlx::query(
                "INSERT INTO download_tasks (downloader_id, user_id, info_hash, alternate_hash, \
                 title, site_id, site_name, media_type, media_source, media_id, season, episodes, \
                 save_path, category, tags, size_bytes, status, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(task.downloader_id)
            .bind(task.user_id)
            .bind(&task.info_hash)
            .bind(insert_alternate)
            .bind(&task.title)
            .bind(task.site_id)
            .bind(task.site_name.as_deref())
            .bind(task.media_type.as_str())
            .bind(task.media_source.as_deref())
            .bind(task.media_id.as_deref())
            .bind(task.season)
            .bind(task.episodes.as_deref())
            .bind(task.save_path.as_deref())
            .bind(task.category.as_deref())
            .bind(&tags)
            .bind(task.size_bytes)
            .bind(task.status.as_str())
            .bind(now)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
            inserted.last_insert_rowid()
        };
        let select_by_id = format!("SELECT {TASK_COLUMNS} FROM download_tasks WHERE id = ?");
        let row = sqlx::query(&select_by_id)
            .bind(task_id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = task_from_row(&row)?;
        transaction.commit().await?;
        Ok(record)
    }

    /// 按 `(downloader_id, info_hash)` 查询任务。
    pub async fn get_by_key(
        &self,
        downloader_id: i64,
        info_hash: &str,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks WHERE downloader_id = ? AND info_hash = ?"
        );
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .bind(info_hash)
            .fetch_optional(self.pools.read())
            .await?;
        match row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }
    }

    /// 按 `(downloader_id, info_hash)` 或已迁移旧别名查询任务（优先精确 info_hash）。
    pub async fn get_by_key_or_alias(
        &self,
        downloader_id: i64,
        info_hash: &str,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE downloader_id = ? AND (info_hash = ? OR alternate_hash = ?) \
             ORDER BY CASE WHEN info_hash = ? THEN 0 ELSE 1 END, id ASC LIMIT 1"
        );
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .bind(info_hash)
            .bind(info_hash)
            .bind(info_hash)
            .fetch_optional(self.pools.read())
            .await?;
        match row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }
    }

    /// 是否存在同一用户、同一剧集身份（数据源 + 媒体 ID + 季号）的剧集提交记录。
    ///
    /// 用于未知总集数的整季包判定：已有同身份任务时不再重复推种。手动电影任务即使带季号也不算。
    pub async fn has_tv_submission(
        &self,
        user_id: i64,
        media_source: &str,
        media_id: &str,
        season: i64,
    ) -> Result<bool, StorageError> {
        let exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM download_tasks \
             WHERE user_id = ? AND media_type = 'tv' AND media_source = ? AND media_id = ? \
             AND season = ?)",
        )
        .bind(user_id)
        .bind(media_source.trim().to_ascii_lowercase())
        .bind(media_id.trim().to_ascii_lowercase())
        .bind(season)
        .fetch_one(self.pools.read())
        .await?;
        Ok(exists != 0)
    }

    /// 1-based 分页返回任务与总数；`user_id` 为 `None` 时返回全部用户的任务。
    pub async fn list_page(
        &self,
        user_id: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<DownloadTaskRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let (total, rows) = match user_id {
            Some(user_id) => {
                let total: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks WHERE user_id = ?")
                        .bind(user_id)
                        .fetch_one(self.pools.read())
                        .await?;
                let sql = format!(
                    "SELECT {TASK_COLUMNS} FROM download_tasks WHERE user_id = ? \
                     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
                );
                let rows = sqlx::query(&sql)
                    .bind(user_id)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(self.pools.read())
                    .await?;
                (total, rows)
            }
            None => {
                let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM download_tasks")
                    .fetch_one(self.pools.read())
                    .await?;
                let sql = format!(
                    "SELECT {TASK_COLUMNS} FROM download_tasks \
                     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
                );
                let rows = sqlx::query(&sql)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(self.pools.read())
                    .await?;
                (total, rows)
            }
        };
        let tasks = rows
            .iter()
            .map(task_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((tasks, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回指定用户（或全部用户）最近创建的至多 `limit` 条任务。
    pub async fn list_for_scope(
        &self,
        user_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<DownloadTaskRecord>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::from(limit);
        let rows = match user_id {
            Some(user_id) => {
                let sql = format!(
                    "SELECT {TASK_COLUMNS} FROM download_tasks WHERE user_id = ? \
                     ORDER BY created_at DESC, id DESC LIMIT ?"
                );
                sqlx::query(&sql)
                    .bind(user_id)
                    .bind(limit)
                    .fetch_all(self.pools.read())
                    .await?
            }
            None => {
                let sql = format!(
                    "SELECT {TASK_COLUMNS} FROM download_tasks \
                     ORDER BY created_at DESC, id DESC LIMIT ?"
                );
                sqlx::query(&sql)
                    .bind(limit)
                    .fetch_all(self.pools.read())
                    .await?
            }
        };
        rows.iter().map(task_from_row).collect()
    }

    /// 更新任务状态并刷新 `updated_at`；任务不存在、归属不同或标识不匹配返回 `Ok(None)`。
    ///
    /// `user_id` 与 `id` 必须来自调用方加载并校验过的任务快照，防止远端请求在途期间
    /// 任务被删除重建或接管后，旧操作改写新记录。
    pub async fn update_status(
        &self,
        downloader_id: i64,
        info_hash: &str,
        user_id: i64,
        task_id: i64,
        status: DownloadStatus,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE download_tasks SET status = ?, updated_at = ? \
             WHERE downloader_id = ? AND info_hash = ? AND user_id = ? AND id = ?",
        )
        .bind(status.as_str())
        .bind(now)
        .bind(downloader_id)
        .bind(info_hash)
        .bind(user_id)
        .bind(task_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE downloader_id = ? AND info_hash = ? AND user_id = ? AND id = ?"
        );
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .bind(info_hash)
            .bind(user_id)
            .bind(task_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按任务主键更新状态并刷新 `updated_at`（不受并发 `info_hash` 迁移影响），返回最新记录。
    pub async fn update_status_by_id(
        &self,
        downloader_id: i64,
        task_id: i64,
        user_id: i64,
        status: DownloadStatus,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE download_tasks SET status = ?, updated_at = ? \
             WHERE id = ? AND downloader_id = ? AND user_id = ?",
        )
        .bind(status.as_str())
        .bind(now)
        .bind(task_id)
        .bind(downloader_id)
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE id = ? AND downloader_id = ? AND user_id = ?"
        );
        let row = sqlx::query(&sql)
            .bind(task_id)
            .bind(downloader_id)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 原子地部分更新任务字段并刷新 `updated_at`；任务不存在、归属不同或标识不匹配返回 `Ok(None)`。
    pub async fn update_fields(
        &self,
        downloader_id: i64,
        info_hash: &str,
        user_id: i64,
        task_id: i64,
        patch: &DownloadTaskPatch,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        if let Some(media_source) = patch
            .media_source
            .as_ref()
            .and_then(|value| value.as_deref())
        {
            validate_media_source(Some(media_source))?;
        }
        let tags = match &patch.tags {
            Some(tags) => Some(encode_tags(tags)?),
            None => None,
        };
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE download_tasks SET \
                title = COALESCE(?, title), \
                site_id = CASE WHEN ? = 1 THEN ? ELSE site_id END, \
                site_name = CASE WHEN ? = 1 THEN ? ELSE site_name END, \
                media_type = COALESCE(?, media_type), \
                media_source = CASE WHEN ? = 1 THEN ? ELSE media_source END, \
                media_id = CASE WHEN ? = 1 THEN ? ELSE media_id END, \
                season = CASE WHEN ? = 1 THEN ? ELSE season END, \
                episodes = CASE WHEN ? = 1 THEN ? ELSE episodes END, \
                save_path = CASE WHEN ? = 1 THEN ? ELSE save_path END, \
                category = CASE WHEN ? = 1 THEN ? ELSE category END, \
                tags = COALESCE(?, tags), \
                size_bytes = COALESCE(?, size_bytes), \
                status = COALESCE(?, status), \
                updated_at = ? \
             WHERE downloader_id = ? AND info_hash = ? AND user_id = ? AND id = ?",
        )
        .bind(patch.title.as_deref())
        .bind(patch.site_id.is_some())
        .bind(patch.site_id.flatten())
        .bind(patch.site_name.is_some())
        .bind(patch.site_name.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.media_type.map(MediaType::as_str))
        .bind(patch.media_source.is_some())
        .bind(
            patch
                .media_source
                .as_ref()
                .and_then(|value| value.as_deref()),
        )
        .bind(patch.media_id.is_some())
        .bind(patch.media_id.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.season.is_some())
        .bind(patch.season.flatten())
        .bind(patch.episodes.is_some())
        .bind(patch.episodes.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.save_path.is_some())
        .bind(patch.save_path.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.category.is_some())
        .bind(patch.category.as_ref().and_then(|value| value.as_deref()))
        .bind(tags.as_deref())
        .bind(patch.size_bytes)
        .bind(patch.status.map(DownloadStatus::as_str))
        .bind(now)
        .bind(downloader_id)
        .bind(info_hash)
        .bind(user_id)
        .bind(task_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE downloader_id = ? AND info_hash = ? AND user_id = ? AND id = ?"
        );
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .bind(info_hash)
            .bind(user_id)
            .bind(task_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按任务主键部分更新字段并刷新 `updated_at`（不受并发 `info_hash` 迁移影响），返回最新记录。
    pub async fn update_fields_by_id(
        &self,
        downloader_id: i64,
        task_id: i64,
        user_id: i64,
        patch: &DownloadTaskPatch,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        if let Some(media_source) = patch
            .media_source
            .as_ref()
            .and_then(|value| value.as_deref())
        {
            validate_media_source(Some(media_source))?;
        }
        let tags = match &patch.tags {
            Some(tags) => Some(encode_tags(tags)?),
            None => None,
        };
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE download_tasks SET \
                title = COALESCE(?, title), \
                site_id = CASE WHEN ? = 1 THEN ? ELSE site_id END, \
                site_name = CASE WHEN ? = 1 THEN ? ELSE site_name END, \
                media_type = COALESCE(?, media_type), \
                media_source = CASE WHEN ? = 1 THEN ? ELSE media_source END, \
                media_id = CASE WHEN ? = 1 THEN ? ELSE media_id END, \
                season = CASE WHEN ? = 1 THEN ? ELSE season END, \
                episodes = CASE WHEN ? = 1 THEN ? ELSE episodes END, \
                save_path = CASE WHEN ? = 1 THEN ? ELSE save_path END, \
                category = CASE WHEN ? = 1 THEN ? ELSE category END, \
                tags = COALESCE(?, tags), \
                size_bytes = COALESCE(?, size_bytes), \
                status = COALESCE(?, status), \
                updated_at = ? \
             WHERE id = ? AND downloader_id = ? AND user_id = ?",
        )
        .bind(patch.title.as_deref())
        .bind(patch.site_id.is_some())
        .bind(patch.site_id.flatten())
        .bind(patch.site_name.is_some())
        .bind(patch.site_name.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.media_type.map(MediaType::as_str))
        .bind(patch.media_source.is_some())
        .bind(
            patch
                .media_source
                .as_ref()
                .and_then(|value| value.as_deref()),
        )
        .bind(patch.media_id.is_some())
        .bind(patch.media_id.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.season.is_some())
        .bind(patch.season.flatten())
        .bind(patch.episodes.is_some())
        .bind(patch.episodes.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.save_path.is_some())
        .bind(patch.save_path.as_ref().and_then(|value| value.as_deref()))
        .bind(patch.category.is_some())
        .bind(patch.category.as_ref().and_then(|value| value.as_deref()))
        .bind(tags.as_deref())
        .bind(patch.size_bytes)
        .bind(patch.status.map(DownloadStatus::as_str))
        .bind(now)
        .bind(task_id)
        .bind(downloader_id)
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE id = ? AND downloader_id = ? AND user_id = ?"
        );
        let row = sqlx::query(&sql)
            .bind(task_id)
            .bind(downloader_id)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 原子迁移任务的 info_hash 键（保留 id / created_at），并将旧 hash 存入 alternate_hash。
    ///
    /// 目标键在 `info_hash` 或 `alternate_hash` 上被其他任务占用时返回 `Conflict`；
    /// 源键、所有者或任务 id 不匹配时返回 `Ok(None)` 且不写入。
    pub async fn migrate_info_hash(
        &self,
        downloader_id: i64,
        old_hash: &str,
        new_hash: &str,
        user_id: i64,
        task_id: i64,
    ) -> Result<Option<DownloadTaskRecord>, StorageError> {
        validate_info_hash(old_hash)?;
        validate_info_hash(new_hash)?;
        if old_hash == new_hash {
            return Err(StorageError::InvalidData(
                "old and new info_hash must differ".to_owned(),
            ));
        }
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let select_or_alias = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE downloader_id = ? AND (info_hash = ? OR alternate_hash = ?)"
        );
        let target_rows = sqlx::query(&select_or_alias)
            .bind(downloader_id)
            .bind(new_hash)
            .bind(new_hash)
            .fetch_all(&mut *transaction)
            .await?;
        if !target_rows.is_empty() {
            let mut allow_self_swap = false;
            if target_rows.len() == 1 {
                let existing = task_from_row(&target_rows[0])?;
                if existing.id == task_id && existing.user_id == user_id {
                    if existing.info_hash == new_hash {
                        transaction.commit().await?;
                        return Ok(Some(existing));
                    }
                    if existing.info_hash == old_hash
                        && existing.alternate_hash.as_deref() == Some(new_hash)
                    {
                        allow_self_swap = true;
                    }
                }
            }
            if !allow_self_swap {
                transaction.rollback().await?;
                return Err(StorageError::Conflict(
                    "download task already exists for target info_hash".to_owned(),
                ));
            }
        }
        let select_source = format!(
            "SELECT {TASK_COLUMNS} FROM download_tasks \
             WHERE id = ? AND downloader_id = ? AND info_hash = ? AND user_id = ?"
        );
        let Some(source_row) = sqlx::query(&select_source)
            .bind(task_id)
            .bind(downloader_id)
            .bind(old_hash)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?
        else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let source_record = task_from_row(&source_row)?;
        let next_alternate = match source_record.alternate_hash.as_deref() {
            Some(alt) if !hashes_same_side(alt, new_hash) => Some(alt.to_owned()),
            _ if !hashes_same_side(old_hash, new_hash) => Some(old_hash.to_owned()),
            _ => None,
        };
        if let Some(alt) = next_alternate.as_deref() {
            let occupied: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM download_tasks \
                 WHERE downloader_id = ? AND id != ? \
                 AND (info_hash = ? OR alternate_hash = ?) LIMIT 1",
            )
            .bind(downloader_id)
            .bind(task_id)
            .bind(alt)
            .bind(alt)
            .fetch_optional(&mut *transaction)
            .await?;
            if occupied.is_some() {
                transaction.rollback().await?;
                return Err(StorageError::Conflict(
                    "download task alternate_hash is already occupied".to_owned(),
                ));
            }
        }
        let result = sqlx::query(
            "UPDATE download_tasks SET info_hash = ?, alternate_hash = ?, \
             updated_at = ? WHERE id = ? AND downloader_id = ? AND info_hash = ? AND user_id = ?",
        )
        .bind(new_hash)
        .bind(next_alternate.as_deref())
        .bind(now)
        .bind(task_id)
        .bind(downloader_id)
        .bind(old_hash)
        .bind(user_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let select_by_id = format!("SELECT {TASK_COLUMNS} FROM download_tasks WHERE id = ?");
        let updated_row = sqlx::query(&select_by_id)
            .bind(task_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match updated_row.as_ref() {
            Some(row) => task_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按 `(downloader_id, info_hash)` 删除任务，返回是否确实删除了记录。
    pub async fn delete_by_key(
        &self,
        downloader_id: i64,
        info_hash: &str,
    ) -> Result<bool, StorageError> {
        let result =
            sqlx::query("DELETE FROM download_tasks WHERE downloader_id = ? AND info_hash = ?")
                .bind(downloader_id)
                .bind(info_hash)
                .execute(self.pools.write())
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 仅当 `alternate_hash` 尚未记录且未被其他任务的 `info_hash`/`alternate_hash` 占用时补齐。
    pub async fn fill_alternate_hash(
        &self,
        downloader_id: i64,
        info_hash: &str,
        user_id: i64,
        task_id: i64,
        alternate_hash: &str,
    ) -> Result<bool, StorageError> {
        validate_info_hash(info_hash)?;
        validate_info_hash(alternate_hash)?;
        if hashes_same_side(alternate_hash, info_hash) {
            return Ok(false);
        }
        let sql = "UPDATE OR IGNORE download_tasks SET alternate_hash = ?, updated_at = ? \
                   WHERE downloader_id = ? AND info_hash = ? AND user_id = ? AND id = ? \
                   AND alternate_hash IS NULL \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM download_tasks other \
                       WHERE other.downloader_id = ? AND other.id != ? \
                       AND (other.info_hash = ? OR other.alternate_hash = ?) \
                   )";
        let result = sqlx::query(sql)
            .bind(alternate_hash)
            .bind(unix_now())
            .bind(downloader_id)
            .bind(info_hash)
            .bind(user_id)
            .bind(task_id)
            .bind(downloader_id)
            .bind(task_id)
            .bind(alternate_hash)
            .bind(alternate_hash)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

fn hashes_same_side(left: &str, right: &str) -> bool {
    left == right
        || (left.len() == 40 && right.len() == 64 && right.starts_with(left))
        || (right.len() == 40 && left.len() == 64 && left.starts_with(right))
}

fn validate_info_hash(info_hash: &str) -> Result<(), StorageError> {
    let valid_length = info_hash.len() == 40 || info_hash.len() == 64;
    let valid_chars = info_hash
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if valid_length && valid_chars {
        Ok(())
    } else {
        Err(StorageError::InvalidData(
            "info_hash must be 40 or 64 lowercase hexadecimal characters".to_owned(),
        ))
    }
}

fn validate_media_source(media_source: Option<&str>) -> Result<(), StorageError> {
    match media_source {
        None | Some("tmdb" | "douban") => Ok(()),
        Some(_) => Err(StorageError::InvalidData(
            "media_source must be tmdb or douban".to_owned(),
        )),
    }
}

fn task_from_row(row: &SqliteRow) -> Result<DownloadTaskRecord, StorageError> {
    let media_type_raw: String = row.try_get("media_type")?;
    let media_type = media_type_raw.parse::<MediaType>().map_err(|error| {
        StorageError::InvalidData(format!("invalid download_tasks.media_type: {error}"))
    })?;
    let status_raw: String = row.try_get("status")?;
    let status = status_raw.parse::<DownloadStatus>().map_err(|error| {
        StorageError::InvalidData(format!("invalid download_tasks.status: {error}"))
    })?;
    let tags_raw: Option<String> = row.try_get("tags")?;
    let tags = match tags_raw {
        Some(text) => serde_json::from_str::<Vec<String>>(&text).map_err(|error| {
            StorageError::InvalidData(format!("invalid download_tasks.tags JSON: {error}"))
        })?,
        None => Vec::new(),
    };
    Ok(DownloadTaskRecord {
        id: row.try_get("id")?,
        downloader_id: row.try_get("downloader_id")?,
        user_id: row.try_get("user_id")?,
        info_hash: row.try_get("info_hash")?,
        alternate_hash: row.try_get("alternate_hash")?,
        title: row.try_get("title")?,
        site_id: row.try_get("site_id")?,
        site_name: row.try_get("site_name")?,
        media_type,
        media_source: row.try_get("media_source")?,
        media_id: row.try_get("media_id")?,
        season: row.try_get("season")?,
        episodes: row.try_get("episodes")?,
        save_path: row.try_get("save_path")?,
        category: row.try_get("category")?,
        tags,
        size_bytes: row.try_get("size_bytes")?,
        status,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}
