//! 播放智能限速配置与每下载器原始限速持久化仓储。
//!
//! 所有写操作均在写连接池上使用 `BEGIN IMMEDIATE` 事务；首次激活下载器时
//! 原子保存原始常规限速，已激活期间绝不覆盖原始保存值，以支持崩溃恢复。

use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

/// 下载器 ID 白名单最大条目数。
pub const MAX_THROTTLE_DOWNLOADER_IDS: usize = 64;
/// 带宽配置上限（KiB/s）。
pub const MAX_THROTTLE_KBPS: i64 = 1_000_000;
/// 冷却时间下限（秒）。
pub const MIN_COOLDOWN_SECS: i64 = 5;
/// 冷却时间上限（秒）。
pub const MAX_COOLDOWN_SECS: i64 = 600;
/// 单下载器最多记录的被暂停种子 hash 数。
pub const MAX_PAUSED_HASHES: usize = 2_000;
/// 诊断文本最大字符数。
const MAX_DIAGNOSTIC_CHARS: usize = 128;

/// 播放智能限速配置（单行表 `playback_throttle_config`，`id = 1`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackThrottleConfig {
    /// 总开关（默认关闭）。
    pub enabled: bool,
    /// 线路总上行带宽（KiB/s，0 表示不做 WAN 上行限速）。
    pub total_upload_kbps: i64,
    /// WAN 安全系数（`1.0..=3.0`）。
    pub wan_safety_factor: f64,
    /// 保底上传（KiB/s，防止断种）。
    pub min_upload_floor_kbps: i64,
    /// 仅 LAN 播放时是否临时暂停 `downloading` 任务（绝不暂停 `seeding`）。
    pub lan_pause_downloading: bool,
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
            total_upload_kbps: 0,
            wan_safety_factor: 1.5,
            min_upload_floor_kbps: 256,
            lan_pause_downloading: false,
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
    pub total_upload_kbps: Option<i64>,
    /// WAN 安全系数。
    pub wan_safety_factor: Option<f64>,
    /// 保底上传（KiB/s）。
    pub min_upload_floor_kbps: Option<i64>,
    /// 局域网播放暂停下载开关。
    pub lan_pause_downloading: Option<bool>,
    /// 冷却秒数。
    pub cooldown_secs: Option<i64>,
    /// 作用下载器 ID 列表。
    pub downloader_ids: Option<Vec<i64>>,
}

/// 下载器原始常规限速快照（激活前查询得到）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThrottleOriginalLimits {
    /// 原始下载限速（字节/秒，0 表示不限速）。
    pub download_limit_bytes: i64,
    /// 原始下载限速是否启用。
    pub download_limit_enabled: bool,
    /// 原始上传限速（字节/秒，0 表示不限速）。
    pub upload_limit_bytes: i64,
    /// 原始上传限速是否启用。
    pub upload_limit_enabled: bool,
}

/// 每下载器限速持久化状态（`playback_throttle_state`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackThrottleState {
    /// 下载器主键。
    pub downloader_id: i64,
    /// 是否处于本次由服务端施加的限速/暂停状态。
    pub active: bool,
    /// 原始下载限速（字节/秒）。
    pub orig_dl_limit_bytes: Option<i64>,
    /// 原始下载限速是否启用。
    pub orig_dl_limit_enabled: Option<bool>,
    /// 原始上传限速（字节/秒）。
    pub orig_up_limit_bytes: Option<i64>,
    /// 原始上传限速是否启用。
    pub orig_up_limit_enabled: Option<bool>,
    /// 本次下发的上传限速（字节/秒）。
    pub applied_up_limit_bytes: Option<i64>,
    /// 仅记录本次由服务端暂停的种子 hash。
    pub paused_hashes: Vec<String>,
    /// 最近一次实效校验时间（Unix 秒）。
    pub last_verified_at: Option<i64>,
    /// 最近一次观测到的上传速率（字节/秒）。
    pub last_observed_up_bps: Option<i64>,
    /// 最近一次实效校验是否通过。
    pub last_verification_ok: Option<bool>,
    /// 最近一次实效校验诊断（安全摘要）。
    pub last_diagnostic: Option<String>,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

const CONFIG_COLUMNS: &str = "id, enabled, total_upload_kbps, wan_safety_factor, \
    min_upload_floor_kbps, lan_pause_downloading, cooldown_secs, downloader_ids_json, updated_at";
const STATE_COLUMNS: &str = "downloader_id, active, orig_dl_limit_bytes, orig_dl_limit_enabled, \
    orig_up_limit_bytes, orig_up_limit_enabled, applied_up_limit_bytes, paused_hashes_json, \
    last_verified_at, last_observed_up_bps, last_verification_ok, last_diagnostic, updated_at";

fn validate_kbps(field: &str, value: i64) -> Result<i64, StorageError> {
    if !(0..=MAX_THROTTLE_KBPS).contains(&value) {
        return Err(StorageError::InvalidData(format!(
            "{field} must be between 0 and {MAX_THROTTLE_KBPS}"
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
    validate_kbps("total_upload_kbps", config.total_upload_kbps)?;
    validate_safety_factor(config.wan_safety_factor)?;
    validate_kbps("min_upload_floor_kbps", config.min_upload_floor_kbps)?;
    if config.min_upload_floor_kbps < 1 {
        return Err(StorageError::InvalidData(
            "min_upload_floor_kbps must be at least 1".to_owned(),
        ));
    }
    validate_cooldown(config.cooldown_secs)?;
    validate_downloader_ids(&config.downloader_ids)?;
    if config.enabled
        && config.total_upload_kbps > 0
        && config.min_upload_floor_kbps > config.total_upload_kbps
    {
        return Err(StorageError::InvalidData(
            "min_upload_floor_kbps must not exceed total_upload_kbps".to_owned(),
        ));
    }
    Ok(())
}

fn sanitize_diagnostic(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_DIAGNOSTIC_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn decode_hashes(raw: &str) -> Result<Vec<String>, StorageError> {
    let parsed: Vec<String> = serde_json::from_str(raw).map_err(|error| {
        StorageError::InvalidData(format!(
            "invalid playback_throttle_state.paused_hashes_json: {error}"
        ))
    })?;
    if parsed.len() > MAX_PAUSED_HASHES {
        return Err(StorageError::InvalidData(format!(
            "paused_hashes_json exceeds {MAX_PAUSED_HASHES} entries"
        )));
    }
    Ok(parsed)
}

fn encode_hashes(hashes: &[String]) -> Result<String, StorageError> {
    let mut normalized: Vec<String> = Vec::with_capacity(hashes.len().min(MAX_PAUSED_HASHES));
    for hash in hashes {
        let trimmed = hash.trim();
        if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
            return Err(StorageError::InvalidData(
                "paused hashes must be non-empty safe strings".to_owned(),
            ));
        }
        if !normalized.iter().any(|existing| existing == trimmed) {
            normalized.push(trimmed.to_owned());
        }
        if normalized.len() >= MAX_PAUSED_HASHES {
            break;
        }
    }
    serde_json::to_string(&normalized)
        .map_err(|error| StorageError::InvalidData(format!("invalid paused hashes JSON: {error}")))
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
        total_upload_kbps: row.try_get("total_upload_kbps")?,
        wan_safety_factor: row.try_get("wan_safety_factor")?,
        min_upload_floor_kbps: row.try_get("min_upload_floor_kbps")?,
        lan_pause_downloading: row.try_get::<i64, _>("lan_pause_downloading")? != 0,
        cooldown_secs: row.try_get("cooldown_secs")?,
        downloader_ids,
        updated_at: row.try_get("updated_at")?,
    })
}

fn state_from_row(row: &SqliteRow) -> Result<PlaybackThrottleState, StorageError> {
    let hashes_json: String = row.try_get("paused_hashes_json")?;
    let last_verification_ok = row
        .try_get::<Option<i64>, _>("last_verification_ok")?
        .map(|value| value != 0);
    Ok(PlaybackThrottleState {
        downloader_id: row.try_get("downloader_id")?,
        active: row.try_get::<i64, _>("active")? != 0,
        orig_dl_limit_bytes: row.try_get("orig_dl_limit_bytes")?,
        orig_dl_limit_enabled: row
            .try_get::<Option<i64>, _>("orig_dl_limit_enabled")?
            .map(|value| value != 0),
        orig_up_limit_bytes: row.try_get("orig_up_limit_bytes")?,
        orig_up_limit_enabled: row
            .try_get::<Option<i64>, _>("orig_up_limit_enabled")?
            .map(|value| value != 0),
        applied_up_limit_bytes: row.try_get("applied_up_limit_bytes")?,
        paused_hashes: decode_hashes(&hashes_json)?,
        last_verified_at: row.try_get("last_verified_at")?,
        last_observed_up_bps: row.try_get("last_observed_up_bps")?,
        last_verification_ok,
        last_diagnostic: row.try_get("last_diagnostic")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// 播放智能限速仓储。
#[derive(Debug, Clone)]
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
            total_upload_kbps: patch
                .total_upload_kbps
                .unwrap_or(existing.total_upload_kbps),
            wan_safety_factor: patch
                .wan_safety_factor
                .unwrap_or(existing.wan_safety_factor),
            min_upload_floor_kbps: patch
                .min_upload_floor_kbps
                .unwrap_or(existing.min_upload_floor_kbps),
            lan_pause_downloading: patch
                .lan_pause_downloading
                .unwrap_or(existing.lan_pause_downloading),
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
             (id, enabled, total_upload_kbps, wan_safety_factor, min_upload_floor_kbps, \
              lan_pause_downloading, cooldown_secs, downloader_ids_json, updated_at) \
             VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled, \
              total_upload_kbps = excluded.total_upload_kbps, \
              wan_safety_factor = excluded.wan_safety_factor, \
              min_upload_floor_kbps = excluded.min_upload_floor_kbps, \
              lan_pause_downloading = excluded.lan_pause_downloading, \
              cooldown_secs = excluded.cooldown_secs, \
              downloader_ids_json = excluded.downloader_ids_json, \
              updated_at = excluded.updated_at",
        )
        .bind(i64::from(merged.enabled))
        .bind(merged.total_upload_kbps)
        .bind(merged.wan_safety_factor)
        .bind(merged.min_upload_floor_kbps)
        .bind(i64::from(merged.lan_pause_downloading))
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

    /// 读取单个下载器状态。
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

    /// 列出全部下载器状态。
    pub async fn list_states(&self) -> Result<Vec<PlaybackThrottleState>, StorageError> {
        let sql = format!(
            "SELECT {STATE_COLUMNS} FROM playback_throttle_state ORDER BY downloader_id ASC"
        );
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(state_from_row).collect()
    }

    /// 原子标记下载器进入激活态并保存原始常规限速。
    ///
    /// 若记录已 `active == 1`，绝不覆盖已保存的原始值，直接返回现有记录。
    pub async fn begin_active(
        &self,
        downloader_id: i64,
        original: &ThrottleOriginalLimits,
        now: i64,
    ) -> Result<PlaybackThrottleState, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql =
            format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state WHERE downloader_id = ?");
        let existing = sqlx::query(&sql)
            .bind(downloader_id)
            .fetch_optional(&mut *transaction)
            .await?;
        if let Some(row) = existing {
            let state = state_from_row(&row)?;
            if state.active {
                transaction.rollback().await?;
                return Ok(state);
            }
        }
        sqlx::query(
            "INSERT INTO playback_throttle_state \
             (downloader_id, active, orig_dl_limit_bytes, orig_dl_limit_enabled, \
              orig_up_limit_bytes, orig_up_limit_enabled, applied_up_limit_bytes, \
              paused_hashes_json, last_verified_at, last_observed_up_bps, \
              last_verification_ok, last_diagnostic, updated_at) \
             VALUES (?, 1, ?, ?, ?, ?, NULL, '[]', NULL, NULL, NULL, NULL, ?) \
             ON CONFLICT(downloader_id) DO UPDATE SET active = 1, \
              orig_dl_limit_bytes = excluded.orig_dl_limit_bytes, \
              orig_dl_limit_enabled = excluded.orig_dl_limit_enabled, \
              orig_up_limit_bytes = excluded.orig_up_limit_bytes, \
              orig_up_limit_enabled = excluded.orig_up_limit_enabled, \
              applied_up_limit_bytes = NULL, paused_hashes_json = '[]', \
              last_verified_at = NULL, last_observed_up_bps = NULL, \
              last_verification_ok = NULL, last_diagnostic = NULL, \
              updated_at = excluded.updated_at",
        )
        .bind(downloader_id)
        .bind(original.download_limit_bytes)
        .bind(i64::from(original.download_limit_enabled))
        .bind(original.upload_limit_bytes)
        .bind(i64::from(original.upload_limit_enabled))
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        let sql =
            format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state WHERE downloader_id = ?");
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .fetch_one(&mut *transaction)
            .await?;
        let state = state_from_row(&row)?;
        transaction.commit().await?;
        Ok(state)
    }

    /// 更新本次下发上传限速与由服务端暂停的 hash 集合。
    pub async fn update_applied(
        &self,
        downloader_id: i64,
        applied_up_limit_bytes: Option<i64>,
        paused_hashes: &[String],
        now: i64,
    ) -> Result<Option<PlaybackThrottleState>, StorageError> {
        let hashes_json = encode_hashes(paused_hashes)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE playback_throttle_state SET applied_up_limit_bytes = ?, \
             paused_hashes_json = ?, updated_at = ? WHERE downloader_id = ?",
        )
        .bind(applied_up_limit_bytes)
        .bind(&hashes_json)
        .bind(now)
        .bind(downloader_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql =
            format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state WHERE downloader_id = ?");
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let state = match row.as_ref() {
            Some(row) => state_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(state)
    }

    /// 写入一次 5 秒实效校验结果。
    pub async fn update_verification(
        &self,
        downloader_id: i64,
        observed_up_bps: i64,
        ok: bool,
        diagnostic: Option<&str>,
        now: i64,
    ) -> Result<Option<PlaybackThrottleState>, StorageError> {
        let diagnostic = sanitize_diagnostic(diagnostic);
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE playback_throttle_state SET last_verified_at = ?, \
             last_observed_up_bps = ?, last_verification_ok = ?, last_diagnostic = ?, \
             updated_at = ? WHERE downloader_id = ?",
        )
        .bind(now)
        .bind(observed_up_bps)
        .bind(i64::from(ok))
        .bind(diagnostic.as_deref())
        .bind(now)
        .bind(downloader_id)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql =
            format!("SELECT {STATE_COLUMNS} FROM playback_throttle_state WHERE downloader_id = ?");
        let row = sqlx::query(&sql)
            .bind(downloader_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let state = match row.as_ref() {
            Some(row) => state_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(state)
    }

    /// 清除激活态与原始值/暂停列表（保留最近一次实效校验诊断）。
    pub async fn clear_active(&self, downloader_id: i64, now: i64) -> Result<bool, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE playback_throttle_state SET active = 0, orig_dl_limit_bytes = NULL, \
             orig_dl_limit_enabled = NULL, orig_up_limit_bytes = NULL, \
             orig_up_limit_enabled = NULL, applied_up_limit_bytes = NULL, \
             paused_hashes_json = '[]', updated_at = ? WHERE downloader_id = ?",
        )
        .bind(now)
        .bind(downloader_id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }
}
