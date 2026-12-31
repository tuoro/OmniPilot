//! 播放智能限速配置与每下载器账本持久化仓储。
//!
//! 状态表只保存崩溃恢复所需的账本（基线、目标、已确认值、待恢复种子），
//! 不保存运行态校验结果。所有写操作均在写连接池上使用 `BEGIN IMMEDIATE` 事务。

use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

/// 下载器 ID 白名单最大条目数。
pub const MAX_THROTTLE_DOWNLOADER_IDS: usize = 64;
/// 带宽配置上限（KiB/s）。
pub const MAX_THROTTLE_KIB: i64 = 1_000_000;
/// 冷却时间下限（秒）。
pub const MIN_COOLDOWN_SECS: i64 = 5;
/// 冷却时间上限（秒）。
pub const MAX_COOLDOWN_SECS: i64 = 600;

/// 播放智能限速配置（单行表 `playback_throttle_config`，`id = 1`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackThrottleConfig {
    /// 总开关（默认关闭）。
    pub enabled: bool,
    /// 线路总上行带宽（KiB/s，0 表示不做 WAN 上行限速）。
    pub total_upload_kib: i64,
    /// WAN 安全系数（`1.0..=3.0`）。
    pub wan_safety_factor: f64,
    /// 保底上传（KiB/s，防止断种）。
    pub min_upload_floor_kib: i64,
    /// 仅 LAN 播放时施加的全局下载限速（KiB/s，0 表示不启用）。
    pub lan_download_limit_kib: i64,
    /// 播放结束后的防抖冷却秒数（`5..=600`）。
    pub cooldown_secs: i64,
    /// 作用下载器 ID（空表示全部启用下载器）。
    pub downloader_ids: Vec<i64>,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl Default for PlaybackThrottleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            total_upload_kib: 0,
            wan_safety_factor: 1.5,
            min_upload_floor_kib: 256,
            lan_download_limit_kib: 0,
            cooldown_secs: 45,
            downloader_ids: Vec::new(),
            updated_at: 0,
        }
    }
}

/// 配置部分更新补丁。
#[derive(Debug, Clone, Default)]
pub struct PlaybackThrottleConfigPatch {
    /// 总开关。
    pub enabled: Option<bool>,
    /// 线路总上行带宽（KiB/s）。
    pub total_upload_kib: Option<i64>,
    /// WAN 安全系数。
    pub wan_safety_factor: Option<f64>,
    /// 保底上传（KiB/s）。
    pub min_upload_floor_kib: Option<i64>,
    /// 局域网播放时施加的全局下载限速（KiB/s，0 表示不启用）。
    pub lan_download_limit_kib: Option<i64>,
    /// 冷却秒数。
    pub cooldown_secs: Option<i64>,
    /// 作用下载器 ID 列表。
    pub downloader_ids: Option<Vec<i64>>,
}

/// 每下载器限速账本状态（`playback_throttle_state`）。
///
/// 只保存“谁占用了哪个下载器、要恢复成什么、已经写了什么、暂停了哪些种子”。
/// 实效校验结果与时间戳属于运行态，不持久化。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackThrottleState {
    /// 下载器主键。
    pub downloader_id: i64,
    /// 用户当前的上传基线（原始值，可为禁用但非零）。
    pub baseline_up_limit_bytes: Option<i64>,
    /// 用户当前的上传基线是否启用。
    pub baseline_up_limit_enabled: Option<bool>,
    /// 本次希望下发的上传限速（下载器量化后的实际字节/秒）。
    pub target_up_limit_bytes: Option<i64>,
    /// 最后一次确认已经写进下载器的上传限速（字节/秒）。
    pub applied_up_limit_bytes: Option<i64>,
    /// 下载方向基线（原始值）。
    pub baseline_dl_limit_bytes: Option<i64>,
    /// 下载方向基线是否启用。
    pub baseline_dl_limit_enabled: Option<bool>,
    /// 下载方向目标限速（字节/秒）。
    pub target_dl_limit_bytes: Option<i64>,
    /// 下载方向已确认写入的限速（字节/秒）。
    pub applied_dl_limit_bytes: Option<i64>,
}

impl PlaybackThrottleState {
    /// 构造一个空账本行。
    #[must_use]
    pub fn empty(downloader_id: i64) -> Self {
        Self {
            downloader_id,
            baseline_up_limit_bytes: None,
            baseline_up_limit_enabled: None,
            target_up_limit_bytes: None,
            applied_up_limit_bytes: None,
            baseline_dl_limit_bytes: None,
            baseline_dl_limit_enabled: None,
            target_dl_limit_bytes: None,
            applied_dl_limit_bytes: None,
        }
    }

    /// 是否仍占用该下载器（任一方向或暂停集合非空）。
    #[must_use]
    pub fn is_occupied(&self) -> bool {
        self.target_up_limit_bytes.is_some()
            || self.applied_up_limit_bytes.is_some()
            || self.target_dl_limit_bytes.is_some()
            || self.applied_dl_limit_bytes.is_some()
    }
}

const CONFIG_COLUMNS: &str = "id, enabled, total_upload_kib, wan_safety_factor, \
    min_upload_floor_kib, lan_download_limit_kib, cooldown_secs, downloader_ids_json, updated_at";
const STATE_COLUMNS: &str = "downloader_id, baseline_up_limit_bytes, \
    baseline_up_limit_enabled, target_up_limit_bytes, applied_up_limit_bytes, \
    baseline_dl_limit_bytes, baseline_dl_limit_enabled, target_dl_limit_bytes, \
    applied_dl_limit_bytes";
fn validate_kib(field: &str, value: i64) -> Result<i64, StorageError> {
    if !(0..=MAX_THROTTLE_KIB).contains(&value) {
        return Err(StorageError::InvalidData(format!(
            "{field} must be between 0 and {MAX_THROTTLE_KIB}"
        )));
    }
    Ok(value)
}

fn validate_safety_factor(value: f64) -> Result<f64, StorageError> {
    if !value.is_finite() || !(1.0..=3.0).contains(&value) {
        return Err(StorageError::InvalidData(
            "wan_safety_factor must be between 1.0 and 3.0".to_owned(),
        ));
    }
    Ok(value)
}

fn validate_cooldown(value: i64) -> Result<i64, StorageError> {
    if !(MIN_COOLDOWN_SECS..=MAX_COOLDOWN_SECS).contains(&value) {
        return Err(StorageError::InvalidData(format!(
            "cooldown_secs must be between {MIN_COOLDOWN_SECS} and {MAX_COOLDOWN_SECS}"
        )));
    }
    Ok(value)
}

fn validate_downloader_ids(ids: &[i64]) -> Result<Vec<i64>, StorageError> {
    if ids.len() > MAX_THROTTLE_DOWNLOADER_IDS {
        return Err(StorageError::InvalidData(format!(
            "downloader_ids exceeds {MAX_THROTTLE_DOWNLOADER_IDS} entries"
        )));
    }
    let mut normalized = Vec::with_capacity(ids.len());
    for id in ids {
        if *id <= 0 {
            return Err(StorageError::InvalidData(
                "downloader_ids must be positive integers".to_owned(),
            ));
        }
        if !normalized.contains(id) {
            normalized.push(*id);
        }
    }
    Ok(normalized)
}

fn validate_config(config: &PlaybackThrottleConfig) -> Result<(), StorageError> {
    validate_kib("total_upload_kib", config.total_upload_kib)?;
    validate_safety_factor(config.wan_safety_factor)?;
    validate_kib("min_upload_floor_kib", config.min_upload_floor_kib)?;
    validate_kib("lan_download_limit_kib", config.lan_download_limit_kib)?;
    if config.min_upload_floor_kib < 1 {
        return Err(StorageError::InvalidData(
            "min_upload_floor_kib must be at least 1".to_owned(),
        ));
    }
    validate_cooldown(config.cooldown_secs)?;
    validate_downloader_ids(&config.downloader_ids)?;
    if config.enabled
        && config.total_upload_kib > 0
        && config.min_upload_floor_kib > config.total_upload_kib
    {
        return Err(StorageError::InvalidData(
            "min_upload_floor_kib must not exceed total_upload_kib".to_owned(),
        ));
    }
    Ok(())
}

fn config_from_row(row: &SqliteRow) -> Result<PlaybackThrottleConfig, StorageError> {
    let ids_json: String = row.try_get("downloader_ids_json")?;
    let downloader_ids: Vec<i64> = serde_json::from_str(&ids_json).map_err(|error| {
        StorageError::InvalidData(format!(
            "invalid playback_throttle_config.downloader_ids_json: {error}"
        ))
    })?;
    let downloader_ids = validate_downloader_ids(&downloader_ids)?;
    Ok(PlaybackThrottleConfig {
        enabled: row.try_get::<i64, _>("enabled")? != 0,
        total_upload_kib: row.try_get("total_upload_kib")?,
        wan_safety_factor: row.try_get("wan_safety_factor")?,
        min_upload_floor_kib: row.try_get("min_upload_floor_kib")?,
        lan_download_limit_kib: row.try_get("lan_download_limit_kib")?,
        cooldown_secs: row.try_get("cooldown_secs")?,
        downloader_ids,
        updated_at: row.try_get("updated_at")?,
    })
}

fn state_from_row(row: &SqliteRow) -> Result<PlaybackThrottleState, StorageError> {
    Ok(PlaybackThrottleState {
        downloader_id: row.try_get("downloader_id")?,
        baseline_up_limit_bytes: row.try_get("baseline_up_limit_bytes")?,
        baseline_up_limit_enabled: row
            .try_get::<Option<i64>, _>("baseline_up_limit_enabled")?
            .map(|value| value != 0),
        target_up_limit_bytes: row.try_get("target_up_limit_bytes")?,
        applied_up_limit_bytes: row.try_get("applied_up_limit_bytes")?,
        baseline_dl_limit_bytes: row.try_get("baseline_dl_limit_bytes")?,
        baseline_dl_limit_enabled: row
            .try_get::<Option<i64>, _>("baseline_dl_limit_enabled")?
            .map(|value| value != 0),
        target_dl_limit_bytes: row.try_get("target_dl_limit_bytes")?,
        applied_dl_limit_bytes: row.try_get("applied_dl_limit_bytes")?,
    })
}

/// 播放智能限速仓储。
pub struct PlaybackThrottleRepo {
    pools: DbPools,
}

impl PlaybackThrottleRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 读取单行配置；缺失时返回默认（默认关闭）。
    pub async fn get_config(&self) -> Result<PlaybackThrottleConfig, StorageError> {
        let sql = format!("SELECT {CONFIG_COLUMNS} FROM playback_throttle_config WHERE id = 1");
        let row = sqlx::query(&sql).fetch_optional(self.pools.read()).await?;
        match row {
            Some(row) => config_from_row(&row),
            None => Ok(PlaybackThrottleConfig::default()),
        }
    }

    /// 原子部分更新配置（`BEGIN IMMEDIATE`）。校验下载器 ID 存在性。
    pub async fn update_config(
        &self,
        patch: &PlaybackThrottleConfigPatch,
    ) -> Result<PlaybackThrottleConfig, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = format!("SELECT {CONFIG_COLUMNS} FROM playback_throttle_config WHERE id = 1");
        let row = sqlx::query(&sql).fetch_optional(&mut *transaction).await?;
        let existing = match row {
            Some(row) => config_from_row(&row)?,
            None => PlaybackThrottleConfig::default(),
        };
        let merged = PlaybackThrottleConfig {
            enabled: patch.enabled.unwrap_or(existing.enabled),
            total_upload_kib: patch.total_upload_kib.unwrap_or(existing.total_upload_kib),
            wan_safety_factor: patch
                .wan_safety_factor
                .unwrap_or(existing.wan_safety_factor),
            min_upload_floor_kib: patch
                .min_upload_floor_kib
                .unwrap_or(existing.min_upload_floor_kib),
            lan_download_limit_kib: patch
                .lan_download_limit_kib
                .unwrap_or(existing.lan_download_limit_kib),
            cooldown_secs: patch.cooldown_secs.unwrap_or(existing.cooldown_secs),
            downloader_ids: patch
                .downloader_ids
                .clone()
                .unwrap_or(existing.downloader_ids),
            updated_at: existing.updated_at,
        };
        validate_config(&merged)?;
        for id in &merged.downloader_ids {
            let exists: i64 =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM downloaders WHERE id = ?)")
                    .bind(id)
                    .fetch_one(&mut *transaction)
                    .await?;
            if exists == 0 {
                transaction.rollback().await?;
                return Err(StorageError::InvalidData(format!(
                    "downloader_ids contains unknown downloader id {id}"
                )));
            }
        }
        let ids_json = serde_json::to_string(&merged.downloader_ids).map_err(|error| {
            StorageError::InvalidData(format!("invalid downloader_ids JSON: {error}"))
        })?;
        let updated_at = unix_now().max(existing.updated_at.saturating_add(1));
        sqlx::query(
            "INSERT INTO playback_throttle_config \
             (id, enabled, total_upload_kib, wan_safety_factor, min_upload_floor_kib, \
              lan_download_limit_kib, cooldown_secs, downloader_ids_json, updated_at) \
             VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled, \
              total_upload_kib = excluded.total_upload_kib, \
              wan_safety_factor = excluded.wan_safety_factor, \
              min_upload_floor_kib = excluded.min_upload_floor_kib, \
              lan_download_limit_kib = excluded.lan_download_limit_kib, \
              cooldown_secs = excluded.cooldown_secs, \
              downloader_ids_json = excluded.downloader_ids_json, \
              updated_at = excluded.updated_at",
        )
        .bind(i64::from(merged.enabled))
        .bind(merged.total_upload_kib)
        .bind(merged.wan_safety_factor)
        .bind(merged.min_upload_floor_kib)
        .bind(merged.lan_download_limit_kib)
        .bind(merged.cooldown_secs)
        .bind(&ids_json)
        .bind(updated_at)
        .execute(&mut *transaction)
        .await?;
        let sql = format!("SELECT {CONFIG_COLUMNS} FROM playback_throttle_config WHERE id = 1");
        let row = sqlx::query(&sql).fetch_one(&mut *transaction).await?;
        let updated = config_from_row(&row)?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 读取单个下载器账本。
    pub async fn get_state(
        &self,
        downloader_id: i64,
    ) -> Result<Option<PlaybackThrottleState>, StorageError> {
        let sql =
            format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state WHERE downloader_id = ?");
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(state_from_row).transpose()
    }

    /// 列出全部下载器账本。
    pub async fn list_states(&self) -> Result<Vec<PlaybackThrottleState>, StorageError> {
        let sql = format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(state_from_row).collect()
    }

    /// 整行保存账本（`BEGIN IMMEDIATE`）。这是状态表唯一的写入口。
    pub async fn save_state(&self, state: &PlaybackThrottleState) -> Result<(), StorageError> {
        if state.baseline_up_limit_bytes.is_some_and(|value| value < 0)
            || state.target_up_limit_bytes.is_some_and(|value| value < 0)
            || state.applied_up_limit_bytes.is_some_and(|value| value < 0)
        {
            return Err(StorageError::InvalidData(
                "throttle limit bytes must be non-negative".to_owned(),
            ));
        }
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO playback_throttle_state \
             (downloader_id, baseline_up_limit_bytes, baseline_up_limit_enabled, \
              target_up_limit_bytes, applied_up_limit_bytes, baseline_dl_limit_bytes, \
              baseline_dl_limit_enabled, target_dl_limit_bytes, applied_dl_limit_bytes) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(downloader_id) DO UPDATE SET \
              baseline_up_limit_bytes = excluded.baseline_up_limit_bytes, \
              baseline_up_limit_enabled = excluded.baseline_up_limit_enabled, \
              target_up_limit_bytes = excluded.target_up_limit_bytes, \
              applied_up_limit_bytes = excluded.applied_up_limit_bytes, \
              baseline_dl_limit_bytes = excluded.baseline_dl_limit_bytes, \
              baseline_dl_limit_enabled = excluded.baseline_dl_limit_enabled, \
              target_dl_limit_bytes = excluded.target_dl_limit_bytes, \
              applied_dl_limit_bytes = excluded.applied_dl_limit_bytes",
        )
        .bind(state.downloader_id)
        .bind(state.baseline_up_limit_bytes)
        .bind(state.baseline_up_limit_enabled.map(i64::from))
        .bind(state.target_up_limit_bytes)
        .bind(state.applied_up_limit_bytes)
        .bind(state.baseline_dl_limit_bytes)
        .bind(state.baseline_dl_limit_enabled.map(i64::from))
        .bind(state.target_dl_limit_bytes)
        .bind(state.applied_dl_limit_bytes)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// 删除账本行（放手完成或下载器删除时调用）。
    pub async fn delete_state(&self, downloader_id: i64) -> Result<bool, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query("DELETE FROM playback_throttle_state WHERE downloader_id = ?")
            .bind(downloader_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }
}
