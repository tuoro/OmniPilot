//! 转移记录仓储：一次文件转移的完整生命周期（pending → completed/skipped/failed/rolled_back）。

use std::fmt;
use std::str::FromStr;

use omni_core::MediaType;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::watch_directory::TransferMode;

const TRANSFER_COLUMNS: &str = "id, user_id, watch_directory_id, source_path, target_path, \
    transfer_mode, status, media_type, media_source, media_id, title, year, season, episode, \
    file_size, nfo_written, artwork_written, error_message, created_at, updated_at";
const MAX_PATH_BYTES: usize = 4_096;
const MAX_ERROR_CHARS: usize = 512;
const MAX_MEDIA_ID_BYTES: usize = 128;
const MAX_TITLE_CHARS: usize = 512;

/// 转移记录状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    /// 已创建记录，文件操作进行中。
    Pending,
    /// 转移成功。
    Completed,
    /// 目标已存在或覆写策略决定跳过。
    Skipped,
    /// 转移失败（错误摘要见 `error_message`）。
    Failed,
    /// 已回滚。
    RolledBack,
}

impl TransferStatus {
    /// 全部取值。
    pub const ALL: [Self; 5] = [
        Self::Pending,
        Self::Completed,
        Self::Skipped,
        Self::Failed,
        Self::RolledBack,
    ];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
        }
    }
}

impl fmt::Display for TransferStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for TransferStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|status| status.as_str() == value)
            .ok_or_else(|| format!("unknown transfer status: {value}"))
    }
}

/// 转移记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransferRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 触发用户（watcher 自动转移或用户删除后为 `None`）。
    pub user_id: Option<i64>,
    /// 监控目录（删除后置空）。
    pub watch_directory_id: Option<i64>,
    /// 源文件路径（规范路径）。
    pub source_path: String,
    /// 目标文件路径。
    pub target_path: String,
    /// 转移方式。
    pub transfer_mode: TransferMode,
    /// 当前状态。
    pub status: TransferStatus,
    /// 识别出的媒体类型。
    pub media_type: Option<MediaType>,
    /// 媒体数据源（`tmdb` / `douban`）。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 媒体标题。
    pub title: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 季号。
    pub season: Option<i64>,
    /// 集号。
    pub episode: Option<i64>,
    /// 源文件字节数。
    pub file_size: i64,
    /// 是否写入 NFO。
    pub nfo_written: bool,
    /// 是否写入封面/背景图。
    pub artwork_written: bool,
    /// 失败原因的安全摘要（绝不包含凭据）。
    pub error_message: Option<String>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建转移记录所需的字段集合。
#[derive(Debug, Clone)]
pub struct NewTransferRecord {
    /// 触发用户。
    pub user_id: Option<i64>,
    /// 监控目录。
    pub watch_directory_id: Option<i64>,
    /// 源文件路径。
    pub source_path: String,
    /// 目标文件路径。
    pub target_path: String,
    /// 转移方式。
    pub transfer_mode: TransferMode,
    /// 初始状态。
    pub status: TransferStatus,
    /// 媒体类型。
    pub media_type: Option<MediaType>,
    /// 媒体数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 媒体标题。
    pub title: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 季号。
    pub season: Option<i64>,
    /// 集号。
    pub episode: Option<i64>,
    /// 源文件字节数。
    pub file_size: i64,
    /// 是否写入 NFO。
    pub nfo_written: bool,
    /// 是否写入封面/背景图。
    pub artwork_written: bool,
    /// 失败原因。
    pub error_message: Option<String>,
}

/// 转移记录部分更新补丁。
///
/// 可空字段遵循 `None` = 保留、`Some(None)` = 清空、`Some(Some(v))` = 设置。
#[derive(Debug, Clone, Default)]
pub struct TransferRecordPatch {
    /// 新状态。
    pub status: Option<TransferStatus>,
    /// 新目标路径。
    pub target_path: Option<String>,
    /// 新媒体类型。
    pub media_type: Option<Option<MediaType>>,
    /// 新媒体数据源。
    pub media_source: Option<Option<String>>,
    /// 新数据源原生 ID。
    pub media_id: Option<Option<String>>,
    /// 新标题。
    pub title: Option<Option<String>>,
    /// 新年份。
    pub year: Option<Option<i64>>,
    /// 新季号。
    pub season: Option<Option<i64>>,
    /// 新集号。
    pub episode: Option<Option<i64>>,
    /// 新文件大小。
    pub file_size: Option<i64>,
    /// 新 NFO 写入标记。
    pub nfo_written: Option<bool>,
    /// 新封面写入标记。
    pub artwork_written: Option<bool>,
    /// 新错误摘要。
    pub error_message: Option<Option<String>>,
}

fn validate_path(raw: &str, field: &str) -> Result<(), StorageError> {
    if raw.trim().is_empty() {
        return Err(StorageError::InvalidData(format!(
            "transfer {field} must not be empty"
        )));
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(StorageError::InvalidData(format!(
            "transfer {field} exceeds {MAX_PATH_BYTES} bytes"
        )));
    }
    if raw.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(StorageError::InvalidData(format!(
            "transfer {field} must not contain control characters"
        )));
    }
    Ok(())
}

fn validate_text(raw: Option<&str>, field: &str, max_chars: usize) -> Result<(), StorageError> {
    let Some(raw) = raw else {
        return Ok(());
    };
    if raw.chars().count() > max_chars {
        return Err(StorageError::InvalidData(format!(
            "transfer {field} exceeds {max_chars} characters"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(format!(
            "transfer {field} must not contain control characters"
        )));
    }
    Ok(())
}

fn sanitize_error(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_ERROR_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

/// 转移记录仓储，对应 `transfer_records` 表。
#[derive(Debug, Clone)]
pub struct TransferRecordRepo {
    pools: DbPools,
}

impl TransferRecordRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 插入一条转移记录并返回落库后的记录。
    pub async fn create(&self, record: &NewTransferRecord) -> Result<TransferRecord, StorageError> {
        validate_path(&record.source_path, "source_path")?;
        validate_path(&record.target_path, "target_path")?;
        validate_text(record.media_source.as_deref(), "media_source", 32)?;
        validate_text(record.media_id.as_deref(), "media_id", MAX_MEDIA_ID_BYTES)?;
        validate_text(record.title.as_deref(), "title", MAX_TITLE_CHARS)?;
        let error_message = sanitize_error(record.error_message.as_deref())?;
        let now = unix_now();
        let result = sqlx::query(
            "INSERT INTO transfer_records (user_id, watch_directory_id, source_path, target_path, \
             transfer_mode, status, media_type, media_source, media_id, title, year, season, episode, \
             file_size, nfo_written, artwork_written, error_message, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(record.user_id)
        .bind(record.watch_directory_id)
        .bind(&record.source_path)
        .bind(&record.target_path)
        .bind(record.transfer_mode.as_str())
        .bind(record.status.as_str())
        .bind(record.media_type.map(MediaType::as_str))
        .bind(record.media_source.as_deref())
        .bind(record.media_id.as_deref())
        .bind(record.title.as_deref())
        .bind(record.year)
        .bind(record.season)
        .bind(record.episode)
        .bind(record.file_size)
        .bind(record.nfo_written)
        .bind(record.artwork_written)
        .bind(error_message.as_deref())
        .bind(now)
        .bind(now)
        .execute(self.pools.write())
        .await?;
        let id = result.last_insert_rowid();
        self.get_by_id(id).await?.ok_or_else(|| {
            StorageError::InvalidData("inserted transfer record vanished".to_owned())
        })
    }

    /// 查询同一监控目录下该源路径与大小是否已有已处理记录。
    ///
    /// 已处理状态包含 `completed` / `skipped` / `rolled_back`；`failed` 不计入，
    /// 允许后续重试；同路径替换为不同大小的新版本会因 `file_size` 不同而返回
    /// `false`。查询命中现有 `ix_transfer_records_source_path` 索引。
    pub async fn has_handled_source(
        &self,
        watch_directory_id: i64,
        source_path: &str,
        file_size: i64,
    ) -> Result<bool, StorageError> {
        let handled: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM transfer_records WHERE source_path = ? AND watch_directory_id = ? \
             AND file_size = ? AND status IN ('completed', 'skipped', 'rolled_back') LIMIT 1",
        )
        .bind(source_path)
        .bind(watch_directory_id)
        .bind(file_size)
        .fetch_optional(self.pools.read())
        .await?;
        Ok(handled.is_some())
    }

    /// 按主键查询转移记录。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<TransferRecord>, StorageError> {
        let sql = format!("SELECT {TRANSFER_COLUMNS} FROM transfer_records WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(transfer_from_row).transpose()
    }

    /// 原子地部分更新转移记录；不存在返回 `Ok(None)`。
    pub async fn update(
        &self,
        id: i64,
        patch: &TransferRecordPatch,
    ) -> Result<Option<TransferRecord>, StorageError> {
        if let Some(path) = patch.target_path.as_deref() {
            validate_path(path, "target_path")?;
        }
        validate_text(
            patch.media_source.as_ref().and_then(|v| v.as_deref()),
            "media_source",
            32,
        )?;
        validate_text(
            patch.media_id.as_ref().and_then(|v| v.as_deref()),
            "media_id",
            MAX_MEDIA_ID_BYTES,
        )?;
        validate_text(
            patch.title.as_ref().and_then(|v| v.as_deref()),
            "title",
            MAX_TITLE_CHARS,
        )?;
        let error_message = match &patch.error_message {
            Some(value) => Some(sanitize_error(value.as_deref())?),
            None => None,
        };
        let (media_type_set, media_type_value) = match patch.media_type {
            None => (false, None),
            Some(value) => (true, value.map(MediaType::as_str)),
        };
        let (media_source_set, media_source_value) = match &patch.media_source {
            None => (false, None),
            Some(value) => (true, value.as_deref()),
        };
        let (media_id_set, media_id_value) = match &patch.media_id {
            None => (false, None),
            Some(value) => (true, value.as_deref()),
        };
        let (title_set, title_value) = match &patch.title {
            None => (false, None),
            Some(value) => (true, value.as_deref()),
        };
        let (year_set, year_value) = match patch.year {
            None => (false, None),
            Some(value) => (true, value),
        };
        let (season_set, season_value) = match patch.season {
            None => (false, None),
            Some(value) => (true, value),
        };
        let (episode_set, episode_value) = match patch.episode {
            None => (false, None),
            Some(value) => (true, value),
        };
        let (error_set, error_value) = match &error_message {
            None => (false, None),
            Some(value) => (true, value.as_deref()),
        };
        let now = unix_now();
        let result = sqlx::query(
            "UPDATE transfer_records SET \
                status = COALESCE(?, status), \
                target_path = COALESCE(?, target_path), \
                media_type = CASE WHEN ? = 1 THEN ? ELSE media_type END, \
                media_source = CASE WHEN ? = 1 THEN ? ELSE media_source END, \
                media_id = CASE WHEN ? = 1 THEN ? ELSE media_id END, \
                title = CASE WHEN ? = 1 THEN ? ELSE title END, \
                year = CASE WHEN ? = 1 THEN ? ELSE year END, \
                season = CASE WHEN ? = 1 THEN ? ELSE season END, \
                episode = CASE WHEN ? = 1 THEN ? ELSE episode END, \
                file_size = COALESCE(?, file_size), \
                nfo_written = COALESCE(?, nfo_written), \
                artwork_written = COALESCE(?, artwork_written), \
                error_message = CASE WHEN ? = 1 THEN ? ELSE error_message END, \
                updated_at = ? \
             WHERE id = ?",
        )
        .bind(patch.status.map(TransferStatus::as_str))
        .bind(patch.target_path.as_deref())
        .bind(media_type_set)
        .bind(media_type_value)
        .bind(media_source_set)
        .bind(media_source_value)
        .bind(media_id_set)
        .bind(media_id_value)
        .bind(title_set)
        .bind(title_value)
        .bind(year_set)
        .bind(year_value)
        .bind(season_set)
        .bind(season_value)
        .bind(episode_set)
        .bind(episode_value)
        .bind(patch.file_size)
        .bind(patch.nfo_written)
        .bind(patch.artwork_written)
        .bind(error_set)
        .bind(error_value)
        .bind(now)
        .bind(id)
        .execute(self.pools.write())
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_by_id(id).await
    }

    /// 1-based 分页返回转移记录与总数。
    ///
    /// `user_id = Some(id)` 时仅返回该用户的记录（普通用户隔离）；`None` 表示
    /// 全量（超级管理员）。`status` 可选过滤。
    pub async fn list_page(
        &self,
        user_id: Option<i64>,
        status: Option<TransferStatus>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<TransferRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM transfer_records \
             WHERE (? IS NULL OR user_id = ?) AND (? IS NULL OR status = ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(status.map(TransferStatus::as_str))
        .bind(status.map(TransferStatus::as_str))
        .fetch_one(self.pools.read())
        .await?;
        let sql = format!(
            "SELECT {TRANSFER_COLUMNS} FROM transfer_records \
             WHERE (? IS NULL OR user_id = ?) AND (? IS NULL OR status = ?) \
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(&sql)
            .bind(user_id)
            .bind(user_id)
            .bind(status.map(TransferStatus::as_str))
            .bind(status.map(TransferStatus::as_str))
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let items = rows
            .iter()
            .map(transfer_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, u64::try_from(total).unwrap_or(0)))
    }
}

fn transfer_from_row(row: &SqliteRow) -> Result<TransferRecord, StorageError> {
    let transfer_raw: String = row.try_get("transfer_mode")?;
    let transfer_mode = transfer_raw.parse::<TransferMode>().map_err(|error| {
        StorageError::InvalidData(format!("invalid transfer_records.transfer_mode: {error}"))
    })?;
    let status_raw: String = row.try_get("status")?;
    let status = status_raw.parse::<TransferStatus>().map_err(|error| {
        StorageError::InvalidData(format!("invalid transfer_records.status: {error}"))
    })?;
    let media_type_raw: Option<String> = row.try_get("media_type")?;
    let media_type = match media_type_raw {
        None => None,
        Some(value) => Some(value.parse::<MediaType>().map_err(|error| {
            StorageError::InvalidData(format!("invalid transfer_records.media_type: {error}"))
        })?),
    };
    Ok(TransferRecord {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        watch_directory_id: row.try_get("watch_directory_id")?,
        source_path: row.try_get("source_path")?,
        target_path: row.try_get("target_path")?,
        transfer_mode,
        status,
        media_type,
        media_source: row.try_get("media_source")?,
        media_id: row.try_get("media_id")?,
        title: row.try_get("title")?,
        year: row.try_get("year")?,
        season: row.try_get("season")?,
        episode: row.try_get("episode")?,
        file_size: row.try_get("file_size")?,
        nfo_written: row.try_get("nfo_written")?,
        artwork_written: row.try_get("artwork_written")?,
        error_message: row.try_get("error_message")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}
