//! 内置纯 Rust 模块配置仓储。
//!
//! `config_json` 通过 [`CredentialVault`] 以
//! `omnipilot:v1:builtin_modules:config:{id}` 为 AAD 静态加密；读取时透明解密，
//! 任何未加密或篡改数据都 fail-closed。模块 ID 严格限定为五个固定白名单值。

use std::fmt;

use serde_json::Value;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

/// 五个内置模块的固定白名单 ID。
pub const BUILTIN_MODULE_IDS: [&str; 5] = [
    "site_checkin",
    "site_stats_sync",
    "notifications",
    "media_refresh",
    "subtitle_fetch",
];
/// 定时模块最小间隔（秒）。
pub const MIN_MODULE_INTERVAL_SECS: i64 = 300;
/// 定时模块最大间隔（秒，7 天）。
pub const MAX_MODULE_INTERVAL_SECS: i64 = 604_800;
/// `last_summary` 最大 UTF-8 字节数。
pub const MAX_MODULE_SUMMARY_BYTES: usize = 512;
const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_STATUS_CHARS: usize = 32;

/// 判断模块 ID 是否属于固定白名单。
#[must_use]
pub fn is_builtin_module_id(id: &str) -> bool {
    BUILTIN_MODULE_IDS.contains(&id)
}

/// 内置模块记录；`config` 为已解密的 JSON 值，不直接序列化输出。
#[derive(Clone)]
pub struct BuiltinModuleRecord {
    /// 固定模块 ID。
    pub id: String,
    /// 是否启用。
    pub enabled: bool,
    /// 已解密的配置对象（未配置时为 `Value::Null`）。
    pub config: Value,
    /// 调度间隔（秒，已钳制到 `[300, 604800]`）。
    pub interval_secs: i64,
    /// 最近运行时间（Unix 秒）。
    pub last_run_at: Option<i64>,
    /// 最近运行状态（例如 `ok` / `error`）。
    pub last_status: Option<String>,
    /// 最近运行安全摘要（≤512 字节，不含凭据）。
    pub last_summary: Option<String>,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl fmt::Debug for BuiltinModuleRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BuiltinModuleRecord")
            .field("id", &self.id)
            .field("enabled", &self.enabled)
            .field("config", &omni_core::REDACTED)
            .field("interval_secs", &self.interval_secs)
            .field("last_run_at", &self.last_run_at)
            .field("last_status", &self.last_status)
            .field("last_summary", &self.last_summary)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 内置模块部分更新补丁。
#[derive(Debug, Clone, Default)]
pub struct BuiltinModulePatch {
    /// 是否启用。
    pub enabled: Option<bool>,
    /// 新配置；`Some(Value::Null)` 清空配置，`None` 保持原值。
    pub config: Option<Value>,
    /// 新调度间隔（仓储层钳制到 `[300, 604800]`）。
    pub interval_secs: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct BuiltinModuleRow {
    id: String,
    enabled: bool,
    config_json: Option<String>,
    interval_secs: i64,
    last_run_at: Option<i64>,
    last_status: Option<String>,
    last_summary: Option<String>,
    updated_at: i64,
}

const MODULE_COLUMNS: &str = "id, enabled, config_json, interval_secs, last_run_at, \
                              last_status, last_summary, updated_at";

fn parse_module_row(
    row: BuiltinModuleRow,
    vault: &CredentialVault,
) -> Result<BuiltinModuleRecord, StorageError> {
    let config = match row.config_json.as_deref() {
        None => Value::Null,
        Some(raw) => {
            if !raw.starts_with(CIPHERTEXT_PREFIX) {
                return Err(StorageError::Encryption(format!(
                    "builtin module {} config is not encrypted",
                    row.id
                )));
            }
            let decrypted = vault.decrypt_field("builtin_modules", "config", &row.id, raw)?;
            serde_json::from_str(&decrypted).map_err(|error| {
                StorageError::InvalidData(format!(
                    "invalid builtin module {} config JSON: {error}",
                    row.id
                ))
            })?
        }
    };
    Ok(BuiltinModuleRecord {
        id: row.id,
        enabled: row.enabled,
        config,
        interval_secs: row
            .interval_secs
            .clamp(MIN_MODULE_INTERVAL_SECS, MAX_MODULE_INTERVAL_SECS),
        last_run_at: row.last_run_at,
        last_status: row.last_status,
        last_summary: row.last_summary,
        updated_at: row.updated_at,
    })
}

fn ensure_module_id(id: &str) -> Result<(), StorageError> {
    if is_builtin_module_id(id) {
        Ok(())
    } else {
        Err(StorageError::InvalidData(format!(
            "unknown builtin module id: {id}"
        )))
    }
}

fn truncate_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_owned()
}

fn sanitize_summary(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    truncate_utf8(cleaned.trim(), MAX_MODULE_SUMMARY_BYTES)
}

/// 内置模块仓储。
#[derive(Debug, Clone)]
pub struct BuiltinModuleRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl BuiltinModuleRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 幂等初始化五个固定模块；缺失行以 `enabled = false` 写入。
    pub async fn ensure_defaults(&self) -> Result<(), StorageError> {
        let now = unix_now();
        let defaults = [
            ("site_checkin", 86_400_i64),
            ("site_stats_sync", 3_600_i64),
            ("notifications", 300_i64),
            ("media_refresh", 300_i64),
            ("subtitle_fetch", 3_600_i64),
        ];
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        for (id, interval) in defaults {
            sqlx::query(
                "INSERT OR IGNORE INTO builtin_modules \
                 (id, enabled, config_json, interval_secs, last_run_at, last_status, last_summary, updated_at) \
                 VALUES (?, 0, NULL, ?, NULL, NULL, NULL, ?)",
            )
            .bind(id)
            .bind(interval)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// 按固定顺序列出全部内置模块。
    pub async fn list_all(&self) -> Result<Vec<BuiltinModuleRecord>, StorageError> {
        let sql = format!(
            "SELECT {MODULE_COLUMNS} FROM builtin_modules ORDER BY CASE id \
             WHEN 'site_checkin' THEN 0 WHEN 'site_stats_sync' THEN 1 \
             WHEN 'notifications' THEN 2 WHEN 'media_refresh' THEN 3 \
             WHEN 'subtitle_fetch' THEN 4 ELSE 5 END"
        );
        let rows = sqlx::query_as::<_, BuiltinModuleRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter()
            .map(|row| parse_module_row(row, &self.vault))
            .collect()
    }

    /// 列出已启用的模块（供运行时按需启动任务）。
    pub async fn list_enabled(&self) -> Result<Vec<BuiltinModuleRecord>, StorageError> {
        let sql = format!(
            "SELECT {MODULE_COLUMNS} FROM builtin_modules WHERE enabled = 1 ORDER BY CASE id \
             WHEN 'site_checkin' THEN 0 WHEN 'site_stats_sync' THEN 1 \
             WHEN 'notifications' THEN 2 WHEN 'media_refresh' THEN 3 \
             WHEN 'subtitle_fetch' THEN 4 ELSE 5 END"
        );
        let rows = sqlx::query_as::<_, BuiltinModuleRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter()
            .map(|row| parse_module_row(row, &self.vault))
            .collect()
    }

    /// 按 ID 查询模块；未知 ID 返回 [`StorageError::InvalidData`]。
    pub async fn get_by_id(&self, id: &str) -> Result<Option<BuiltinModuleRecord>, StorageError> {
        ensure_module_id(id)?;
        let sql = format!("SELECT {MODULE_COLUMNS} FROM builtin_modules WHERE id = ?");
        let row = sqlx::query_as::<_, BuiltinModuleRow>(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.map(|row| parse_module_row(row, &self.vault))
            .transpose()
    }

    /// 部分更新模块；配置 JSON 以行绑定 AAD 加密落盘，间隔自动钳制。
    ///
    /// 读取当前行、合并补丁、写回与回读都在写池的 `BEGIN IMMEDIATE` 事务内完成，
    /// 并发更新不同字段时不会用陈旧快照覆盖彼此的修改。
    pub async fn update(
        &self,
        id: &str,
        patch: &BuiltinModulePatch,
    ) -> Result<Option<BuiltinModuleRecord>, StorageError> {
        ensure_module_id(id)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = format!("SELECT {MODULE_COLUMNS} FROM builtin_modules WHERE id = ?");
        let row = sqlx::query_as::<_, BuiltinModuleRow>(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let current = parse_module_row(row, &self.vault)?;
        let enabled = patch.enabled.unwrap_or(current.enabled);
        let interval = patch
            .interval_secs
            .unwrap_or(current.interval_secs)
            .clamp(MIN_MODULE_INTERVAL_SECS, MAX_MODULE_INTERVAL_SECS);
        let config_cipher = match &patch.config {
            None => None,
            Some(Value::Null) => Some(None),
            Some(value) => {
                if !value.is_object() {
                    return Err(StorageError::InvalidData(
                        "builtin module config must be a JSON object or null".to_owned(),
                    ));
                }
                let encoded = serde_json::to_string(value).map_err(|error| {
                    StorageError::InvalidData(format!("invalid module config JSON: {error}"))
                })?;
                if encoded.len() > MAX_CONFIG_BYTES {
                    return Err(StorageError::InvalidData(
                        "builtin module config exceeds 65536 bytes".to_owned(),
                    ));
                }
                Some(Some(self.vault.encrypt_field(
                    "builtin_modules",
                    "config",
                    id,
                    &encoded,
                )?))
            }
        };
        let now = unix_now();
        match config_cipher {
            Some(None) => {
                sqlx::query(
                    "UPDATE builtin_modules SET enabled = ?, config_json = NULL, \
                     interval_secs = ?, updated_at = ? WHERE id = ?",
                )
                .bind(enabled)
                .bind(interval)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            }
            Some(Some(cipher)) => {
                sqlx::query(
                    "UPDATE builtin_modules SET enabled = ?, config_json = ?, \
                     interval_secs = ?, updated_at = ? WHERE id = ?",
                )
                .bind(enabled)
                .bind(&cipher)
                .bind(interval)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            }
            None => {
                sqlx::query(
                    "UPDATE builtin_modules SET enabled = ?, interval_secs = ?, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(enabled)
                .bind(interval)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            }
        }
        let row = sqlx::query_as::<_, BuiltinModuleRow>(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = parse_module_row(row, &self.vault)?;
        transaction.commit().await?;
        Ok(Some(record))
    }

    /// 记录一次运行结果；摘要截断到 512 字节并清除控制字符。
    pub async fn record_run(
        &self,
        id: &str,
        status: &str,
        summary: &str,
    ) -> Result<Option<BuiltinModuleRecord>, StorageError> {
        ensure_module_id(id)?;
        let status: String = status
            .chars()
            .filter(|character| !character.is_control())
            .take(MAX_STATUS_CHARS)
            .collect();
        let status = if status.is_empty() {
            "ok".to_owned()
        } else {
            status
        };
        let summary = sanitize_summary(summary);
        let now = unix_now();
        let result = sqlx::query(
            "UPDATE builtin_modules SET last_run_at = ?, last_status = ?, \
             last_summary = ?, updated_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(&status)
        .bind(&summary)
        .bind(now)
        .bind(id)
        .execute(self.pools.write())
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_by_id(id).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        BUILTIN_MODULE_IDS, BuiltinModulePatch, BuiltinModuleRepo, MAX_MODULE_SUMMARY_BYTES,
        MIN_MODULE_INTERVAL_SECS,
    };
    use crate::database::Database;
    use crate::test_support::temp_dir;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    #[tokio::test]
    async fn defaults_are_disabled_and_config_is_encrypted() {
        let dir = temp_dir("builtin-modules");
        let db = Database::init(
            &format!("sqlite://{}", dir.path().join("omnipilot.db").display()),
            1,
        )
        .await
        .expect("db");
        let vault = CredentialVault::generate().expect("vault");
        let repo = BuiltinModuleRepo::new(db.pool().clone(), vault);
        repo.ensure_defaults().await.expect("defaults");
        let modules = repo.list_all().await.expect("list");
        assert_eq!(modules.len(), BUILTIN_MODULE_IDS.len());
        assert!(modules.iter().all(|module| !module.enabled));
        let updated = repo
            .update(
                "subtitle_fetch",
                &BuiltinModulePatch {
                    enabled: Some(true),
                    config: Some(json!({"token": "secret-value", "target_dir": "/tmp"})),
                    interval_secs: Some(1),
                },
            )
            .await
            .expect("update")
            .expect("present");
        assert!(updated.enabled);
        assert_eq!(updated.interval_secs, MIN_MODULE_INTERVAL_SECS);
        let raw: String = sqlx::query_scalar(
            "SELECT config_json FROM builtin_modules WHERE id = 'subtitle_fetch'",
        )
        .fetch_one(db.pool())
        .await
        .expect("raw");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("secret-value"));
        let long = "x".repeat(MAX_MODULE_SUMMARY_BYTES * 2);
        let recorded = repo
            .record_run("subtitle_fetch", "ok", &long)
            .await
            .expect("record")
            .expect("present");
        assert!(
            recorded
                .last_summary
                .as_deref()
                .is_some_and(|summary| summary.len() <= MAX_MODULE_SUMMARY_BYTES)
        );
        db.close().await;
    }
}
