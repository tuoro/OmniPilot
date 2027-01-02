//! 播放智能限速配置与每下载器账本持久化仓储。
//!
//! 状态表只保存崩溃恢复所需的账本（用户原值和我们写过的值），不保存运行态校验结果。
//! 所有写操作均在写连接池上使用 `BEGIN IMMEDIATE` 事务。

use omni_core::SpeedLimit;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::DownloaderRecord;
use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

/// 下载器 ID 白名单最大条目数。
const MAX_THROTTLE_DOWNLOADER_IDS: usize = 64;
/// 带宽配置上限（KiB/s）。
pub const MAX_THROTTLE_KIB: i64 = 1_000_000;
/// 冷却时间下限（秒）。
pub const MIN_COOLDOWN_SECS: i64 = 5;
/// 冷却时间上限（秒）。
pub const MAX_COOLDOWN_SECS: i64 = 600;
/// 单方向账本最多保留的写入值个数。
pub const MAX_THROTTLE_WRITTEN: usize = 64;

/// 播放智能限速配置（单行表 `playback_throttle_config`，`id = 1`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackThrottleConfig {
    /// 总开关（默认关闭）。
    pub enabled: bool,
    /// 所有下载器合计的线路总上行带宽（KiB/s，0 表示不做 WAN 上行限速）。
    pub total_upload_kib: i64,
    /// WAN 安全系数（`1.0..=3.0`）。
    pub wan_safety_factor: f64,
    /// 所有下载器合计的保底上传（KiB/s，防止断种）。
    pub min_upload_floor_kib: i64,
    /// 仅 LAN 播放时施加给所有下载器合计的下载限速（KiB/s，0 表示不启用）。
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

impl PlaybackThrottleConfig {
    /// 下载器是否启用且被当前配置选中。
    #[must_use]
    pub fn targets(&self, record: &DownloaderRecord) -> bool {
        record.is_active
            && (self.downloader_ids.is_empty() || self.downloader_ids.contains(&record.id))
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

/// 单方向账本：用户基线与本次租约写过的所有数值。
///
/// `written` 按时间顺序保存，最后一项是当前目标；写入前先追加并落库，
/// 因此没写成、响应丢失、写完断电和下载器读回任意旧值都能认出来。
/// 还原写成功后账本仍留着，直到下一次检查读到的不再是写过的值。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ThrottleLedger {
    /// 用户基线（原始值，可为禁用但非零）。
    pub baseline: Option<SpeedLimit>,
    /// 本次租约写入过的数值：写前先记入，最多 [`MAX_THROTTLE_WRITTEN`] 个，超出丢最旧的。
    pub written: Vec<u64>,
}

impl ThrottleLedger {
    /// 是否仍占用该方向。
    #[must_use]
    pub fn is_occupied(&self) -> bool {
        self.baseline.is_some() || !self.written.is_empty()
    }
}

/// 每下载器限速账本状态（`playback_throttle_state`）。
///
/// 整行以单列 JSON 持久化；`ledgers` 顺序为常规上传、常规下载、备用上传、备用下载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackThrottleState {
    /// 下载器主键。
    pub downloader_id: i64,
    /// 四个通道账本。
    pub ledgers: [ThrottleLedger; 4],
    /// 账本记的是哪个地址（规范化后），换地址后第一次检查据此认出新机器。
    pub endpoint: String,
}

impl PlaybackThrottleState {
    /// 新建空账本状态。
    #[must_use]
    pub fn new(downloader_id: i64) -> Self {
        Self {
            downloader_id,
            ledgers: std::array::from_fn(|_| ThrottleLedger::default()),
            endpoint: String::new(),
        }
    }

    /// 是否仍占用该下载器。
    #[must_use]
    pub fn is_occupied(&self) -> bool {
        self.ledgers.iter().any(ThrottleLedger::is_occupied)
    }
}

const CONFIG_COLUMNS: &str = "id, enabled, total_upload_kib, wan_safety_factor, \
    min_upload_floor_kib, lan_download_limit_kib, cooldown_secs, downloader_ids_json, updated_at";
const STATE_COLUMNS: &str = "downloader_id, ledger_json, endpoint";

/// 校验并归一化下载器编号白名单（正整数、去重、最多 64 项）。
pub fn validate_downloader_ids(ids: &[i64]) -> Result<Vec<i64>, StorageError> {
    if ids.len() > MAX_THROTTLE_DOWNLOADER_IDS {
        return Err(StorageError::InvalidData(format!(
            "downloader_ids 不能超过 {MAX_THROTTLE_DOWNLOADER_IDS} 项"
        )));
    }
    let mut normalized = Vec::with_capacity(ids.len());
    for id in ids {
        if *id <= 0 {
            return Err(StorageError::InvalidData(
                "downloader_ids 必须为正整数".to_owned(),
            ));
        }
        if !normalized.contains(id) {
            normalized.push(*id);
        }
    }
    Ok(normalized)
}

fn config_from_row(row: &SqliteRow) -> Result<PlaybackThrottleConfig, StorageError> {
    let ids_json: String = row.try_get("downloader_ids_json")?;
    let downloader_ids: Vec<i64> = serde_json::from_str(&ids_json).map_err(|error| {
        StorageError::CorruptData(format!(
            "invalid playback_throttle_config.downloader_ids_json: {error}"
        ))
    })?;
    let downloader_ids = validate_downloader_ids(&downloader_ids)
        .map_err(|error| StorageError::CorruptData(error.to_string()))?;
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

fn parse_ledgers(json: &str) -> Result<[ThrottleLedger; 4], StorageError> {
    serde_json::from_str(json).map_err(|error| {
        StorageError::CorruptData(format!(
            "invalid playback_throttle_state.ledger_json: {error}"
        ))
    })
}

fn state_from_row(row: &SqliteRow) -> Result<PlaybackThrottleState, StorageError> {
    let json: String = row.try_get("ledger_json")?;
    Ok(PlaybackThrottleState {
        downloader_id: row.try_get("downloader_id")?,
        ledgers: parse_ledgers(&json)?,
        endpoint: row.try_get("endpoint")?,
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
        let downloader_ids = match &patch.downloader_ids {
            Some(ids) => validate_downloader_ids(ids)?,
            None => existing.downloader_ids,
        };
        let mut merged = PlaybackThrottleConfig {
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
            downloader_ids,
            updated_at: existing.updated_at,
        };
        if merged.total_upload_kib > 0 && merged.min_upload_floor_kib > merged.total_upload_kib {
            transaction.rollback().await?;
            return Err(StorageError::InvalidData(
                "min_upload_floor_kib 必须不大于 total_upload_kib".to_owned(),
            ));
        }
        if patch.downloader_ids.is_some() {
            for id in &merged.downloader_ids {
                let exists: i64 =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM downloaders WHERE id = ?)")
                        .bind(id)
                        .fetch_one(&mut *transaction)
                        .await?;
                if exists == 0 {
                    transaction.rollback().await?;
                    return Err(StorageError::InvalidData(format!(
                        "downloader_ids 包含不存在的下载器 {id}"
                    )));
                }
            }
        }
        let ids_json = serde_json::to_string(&merged.downloader_ids).map_err(|error| {
            StorageError::InvalidData(format!("invalid downloader_ids JSON: {error}"))
        })?;
        let updated_at = unix_now().max(existing.updated_at.saturating_add(1));
        merged.updated_at = updated_at;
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
        transaction.commit().await?;
        Ok(merged)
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

    /// 该下载器是否有账本行（不解析内容，损坏的账本也算有）。
    pub async fn has_state(&self, downloader_id: i64) -> Result<bool, StorageError> {
        let row = sqlx::query("SELECT 1 FROM playback_throttle_state WHERE downloader_id = ?")
            .bind(downloader_id)
            .fetch_optional(self.pools.read())
            .await?;
        Ok(row.is_some())
    }

    /// 列出全部下载器账本。
    pub async fn list_states(&self) -> Result<Vec<PlaybackThrottleState>, StorageError> {
        let sql = format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(state_from_row).collect()
    }

    /// 整行持久落盘（`synchronous = FULL` + `BEGIN IMMEDIATE`）。这是状态表唯一的写入口。
    pub async fn save_state(&self, state: &PlaybackThrottleState) -> Result<(), StorageError> {
        let ledger_json = serde_json::to_string(&state.ledgers).map_err(|error| {
            StorageError::InvalidData(format!("invalid throttle ledger JSON: {error}"))
        })?;
        let mut transaction = self
            .pools
            .write()
            .begin_with("PRAGMA synchronous = FULL; BEGIN IMMEDIATE")
            .await?;
        sqlx::query(
            "INSERT INTO playback_throttle_state (downloader_id, ledger_json, endpoint) \
             VALUES (?, ?, ?) \
             ON CONFLICT(downloader_id) DO UPDATE SET ledger_json = excluded.ledger_json, \
             endpoint = excluded.endpoint",
        )
        .bind(state.downloader_id)
        .bind(&ledger_json)
        .bind(&state.endpoint)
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
