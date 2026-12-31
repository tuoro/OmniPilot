//! 通知渠道仓储。
//!
//! 渠道配置 JSON 通过 [`CredentialVault`] 以
//! `omnipilot:v1:notification_channels:config:{id}` 为 AAD 静态加密，任何未加密
//! 或篡改数据均 fail-closed。API 层只输出脱敏摘要，不直接序列化 `config`。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const MAX_NAME_CHARS: usize = 64;
const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_EVENTS: usize = 32;
const MAX_EVENT_BYTES: usize = 64;
const MAX_CHANNELS: usize = 128;

/// 当前系统真实发射的事件名称白名单。
pub const SUPPORTED_EVENT_NAMES: [&str; 11] = [
    "settings_updated",
    "site_updated",
    "site_deleted",
    "search_completed",
    "download_added",
    "download_updated",
    "download_deleted",
    "transfer_completed",
    "transfer_failed",
    "transfer_rolled_back",
    "subscription_checked",
];

/// 通知渠道类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    /// Telegram Bot。
    Telegram,
    /// 企业微信机器人。
    Wecom,
    /// Bark。
    Bark,
    /// 自定义 Webhook。
    Webhook,
}

impl NotificationKind {
    /// 全部渠道类型。
    pub const ALL: [Self; 4] = [Self::Telegram, Self::Wecom, Self::Bark, Self::Webhook];

    /// 稳定字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Wecom => "wecom",
            Self::Bark => "bark",
            Self::Webhook => "webhook",
        }
    }
}

impl fmt::Display for NotificationKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for NotificationKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| format!("unknown notification kind: {value}"))
    }
}

/// 通知渠道记录（`config` 为已解密 JSON，不参与序列化）。
#[derive(Clone)]
pub struct NotificationChannelRecord {
    /// 主键。
    pub id: i64,
    /// 唯一名称。
    pub name: String,
    /// 渠道类型。
    pub kind: NotificationKind,
    /// 已解密配置。
    pub config: Value,
    /// 订阅的事件名列表；空表示全部事件。
    pub events: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl fmt::Debug for NotificationChannelRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NotificationChannelRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("config", &omni_core::REDACTED)
            .field("events", &self.events)
            .field("enabled", &self.enabled)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 创建通知渠道输入。
#[derive(Debug, Clone)]
pub struct NewNotificationChannel {
    /// 名称。
    pub name: String,
    /// 渠道类型。
    pub kind: NotificationKind,
    /// 配置对象（可含凭据）。
    pub config: Value,
    /// 事件过滤列表。
    pub events: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
}

/// 通知渠道部分更新补丁。
#[derive(Debug, Clone, Default)]
pub struct NotificationChannelPatch {
    /// 新名称。
    pub name: Option<String>,
    /// 新类型。
    pub kind: Option<NotificationKind>,
    /// 新配置。
    pub config: Option<Value>,
    /// 新事件过滤列表。
    pub events: Option<Vec<String>>,
    /// 新启用状态。
    pub enabled: Option<bool>,
}

#[derive(Debug, sqlx::FromRow)]
struct NotificationRow {
    id: i64,
    name: String,
    kind: String,
    config_json: String,
    events_json: String,
    enabled: bool,
    created_at: i64,
    updated_at: i64,
}

const CHANNEL_COLUMNS: &str =
    "id, name, kind, config_json, events_json, enabled, created_at, updated_at";

fn validate_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "notification channel name must be 1..={MAX_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "notification channel name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_config(value: &Value) -> Result<(), StorageError> {
    if !value.is_object() {
        return Err(StorageError::InvalidData(
            "notification channel config must be a JSON object".to_owned(),
        ));
    }
    let encoded = serde_json::to_string(value)
        .map_err(|error| StorageError::InvalidData(format!("invalid config JSON: {error}")))?;
    if encoded.len() > MAX_CONFIG_BYTES {
        return Err(StorageError::InvalidData(
            "notification channel config exceeds 65536 bytes".to_owned(),
        ));
    }
    Ok(())
}

/// 校验并归一化事件过滤列表；空列表表示全部事件。
pub fn validate_event_names(events: &[String]) -> Result<Vec<String>, StorageError> {
    if events.len() > MAX_EVENTS {
        return Err(StorageError::InvalidData(format!(
            "event filter cannot contain more than {MAX_EVENTS} entries"
        )));
    }
    let mut normalized = Vec::with_capacity(events.len());
    for event in events {
        let trimmed = event.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_EVENT_BYTES {
            return Err(StorageError::InvalidData(
                "event filter entry is invalid".to_owned(),
            ));
        }
        if !SUPPORTED_EVENT_NAMES.contains(&trimmed) {
            return Err(StorageError::InvalidData(format!(
                "unsupported event name: {trimmed}"
            )));
        }
        if !normalized
            .iter()
            .any(|existing: &String| existing == trimmed)
        {
            normalized.push(trimmed.to_owned());
        }
    }
    Ok(normalized)
}

fn map_unique_conflict(error: sqlx::Error) -> StorageError {
    if error
        .as_database_error()
        .is_some_and(|database| database.is_unique_violation())
    {
        StorageError::Conflict("notification channel name already exists".to_owned())
    } else {
        StorageError::Database(error)
    }
}

fn parse_row(
    row: NotificationRow,
    vault: &CredentialVault,
) -> Result<NotificationChannelRecord, StorageError> {
    let kind = row
        .kind
        .parse::<NotificationKind>()
        .map_err(StorageError::InvalidData)?;
    if !row.config_json.starts_with(CIPHERTEXT_PREFIX) {
        return Err(StorageError::Encryption(format!(
            "notification channel {} config is not encrypted",
            row.id
        )));
    }
    let decrypted =
        vault.decrypt_field("notification_channels", "config", row.id, &row.config_json)?;
    let config: Value = serde_json::from_str(&decrypted).map_err(|error| {
        StorageError::InvalidData(format!("invalid notification config JSON: {error}"))
    })?;
    let events: Vec<String> = serde_json::from_str(&row.events_json)
        .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
    Ok(NotificationChannelRecord {
        id: row.id,
        name: row.name,
        kind,
        config,
        events,
        enabled: row.enabled,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

/// 通知渠道仓储。
#[derive(Debug, Clone)]
pub struct NotificationChannelRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl NotificationChannelRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 创建通知渠道；名称重复（不区分大小写）返回 [`StorageError::Conflict`]。
    pub async fn create(
        &self,
        input: &NewNotificationChannel,
    ) -> Result<NotificationChannelRecord, StorageError> {
        let name = validate_name(&input.name)?;
        validate_config(&input.config)?;
        let events = validate_event_names(&input.events)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notification_channels")
            .fetch_one(&mut *transaction)
            .await?;
        if existing >= i64::try_from(MAX_CHANNELS).unwrap_or(i64::MAX) {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(
                "notification channel limit reached".to_owned(),
            ));
        }
        let events_json = serde_json::to_string(&events)
            .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
        let now = unix_now();
        let result = sqlx::query(
            "INSERT INTO notification_channels \
             (name, kind, config_json, events_json, enabled, created_at, updated_at) \
             VALUES (?, ?, '', ?, ?, ?, ?)",
        )
        .bind(&name)
        .bind(input.kind.as_str())
        .bind(&events_json)
        .bind(input.enabled)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(map_unique_conflict)?;
        let id = result.last_insert_rowid();
        let encoded = serde_json::to_string(&input.config).map_err(|error| {
            StorageError::InvalidData(format!("invalid notification config JSON: {error}"))
        })?;
        let cipher = self
            .vault
            .encrypt_field("notification_channels", "config", id, &encoded)?;
        sqlx::query("UPDATE notification_channels SET config_json = ? WHERE id = ?")
            .bind(&cipher)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        let sql = format!("SELECT {CHANNEL_COLUMNS} FROM notification_channels WHERE id = ?");
        let row = sqlx::query_as::<_, NotificationRow>(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = parse_row(row, &self.vault)?;
        transaction.commit().await?;
        Ok(record)
    }

    /// 列出全部通知渠道，按主键升序。
    pub async fn list_all(&self) -> Result<Vec<NotificationChannelRecord>, StorageError> {
        let sql = format!("SELECT {CHANNEL_COLUMNS} FROM notification_channels ORDER BY id");
        let rows = sqlx::query_as::<_, NotificationRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter()
            .map(|row| parse_row(row, &self.vault))
            .collect()
    }

    /// 列出已启用的通知渠道。
    pub async fn list_enabled(&self) -> Result<Vec<NotificationChannelRecord>, StorageError> {
        let sql = format!(
            "SELECT {CHANNEL_COLUMNS} FROM notification_channels WHERE enabled = 1 ORDER BY id"
        );
        let rows = sqlx::query_as::<_, NotificationRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter()
            .map(|row| parse_row(row, &self.vault))
            .collect()
    }

    /// 按主键查询通知渠道。
    pub async fn get_by_id(
        &self,
        id: i64,
    ) -> Result<Option<NotificationChannelRecord>, StorageError> {
        let sql = format!("SELECT {CHANNEL_COLUMNS} FROM notification_channels WHERE id = ?");
        let row = sqlx::query_as::<_, NotificationRow>(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.map(|row| parse_row(row, &self.vault)).transpose()
    }

    /// 部分更新通知渠道；配置重新以当前行 AAD 加密。
    ///
    /// 读取当前行、合并补丁、写回与回读都在写池的 `BEGIN IMMEDIATE` 事务内完成，
    /// 并发更新不同字段时不会用陈旧快照覆盖彼此的修改。
    pub async fn update(
        &self,
        id: i64,
        patch: &NotificationChannelPatch,
    ) -> Result<Option<NotificationChannelRecord>, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = format!("SELECT {CHANNEL_COLUMNS} FROM notification_channels WHERE id = ?");
        let row = sqlx::query_as::<_, NotificationRow>(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let current = parse_row(row, &self.vault)?;
        let name = match patch.name.as_deref() {
            Some(raw) => validate_name(raw)?,
            None => current.name.clone(),
        };
        let kind = patch.kind.unwrap_or(current.kind);
        let config = patch.config.as_ref().unwrap_or(&current.config);
        validate_config(config)?;
        let events = match &patch.events {
            Some(events) => validate_event_names(events)?,
            None => current.events.clone(),
        };
        let events_json = serde_json::to_string(&events)
            .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
        let enabled = patch.enabled.unwrap_or(current.enabled);
        let encoded = serde_json::to_string(config).map_err(|error| {
            StorageError::InvalidData(format!("invalid notification config JSON: {error}"))
        })?;
        let cipher = self
            .vault
            .encrypt_field("notification_channels", "config", id, &encoded)?;
        let now = unix_now();
        sqlx::query(
            "UPDATE notification_channels SET name = ?, kind = ?, config_json = ?, \
             events_json = ?, enabled = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&name)
        .bind(kind.as_str())
        .bind(&cipher)
        .bind(&events_json)
        .bind(enabled)
        .bind(now)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(map_unique_conflict)?;
        let row = sqlx::query_as::<_, NotificationRow>(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = parse_row(row, &self.vault)?;
        transaction.commit().await?;
        Ok(Some(record))
    }

    /// 删除通知渠道。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM notification_channels WHERE id = ?")
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        NewNotificationChannel, NotificationChannelPatch, NotificationChannelRepo, NotificationKind,
    };
    use crate::database::Database;
    use crate::test_support::temp_dir;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    #[tokio::test]
    async fn channel_config_is_encrypted_and_update_round_trips() {
        let dir = temp_dir("notification-channels");
        let db = Database::init(
            &format!("sqlite://{}", dir.path().join("omnipilot.db").display()),
            1,
        )
        .await
        .expect("db");
        let vault = CredentialVault::generate().expect("vault");
        let repo = NotificationChannelRepo::new(db.pool().clone(), vault);
        let created = repo
            .create(&NewNotificationChannel {
                name: "ops".to_owned(),
                kind: NotificationKind::Webhook,
                config: json!({"url": "https://example.com/hook", "secret": "top-secret"}),
                events: vec!["transfer_completed".to_owned()],
                enabled: true,
            })
            .await
            .expect("create");
        assert_eq!(created.events, vec!["transfer_completed".to_owned()]);
        let raw: String =
            sqlx::query_scalar("SELECT config_json FROM notification_channels WHERE id = ?")
                .bind(created.id)
                .fetch_one(db.pool())
                .await
                .expect("raw");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("top-secret"));
        let updated = repo
            .update(
                created.id,
                &NotificationChannelPatch {
                    enabled: Some(false),
                    ..NotificationChannelPatch::default()
                },
            )
            .await
            .expect("update")
            .expect("present");
        assert!(!updated.enabled);
        assert_eq!(updated.config["secret"], "top-secret");
        assert!(repo.delete(created.id).await.expect("delete"));
        db.close().await;
    }

    #[tokio::test]
    async fn notification_channel_cap_is_enforced() {
        let dir = temp_dir("notification-cap");
        let db = Database::init(
            &format!("sqlite://{}", dir.path().join("omnipilot.db").display()),
            1,
        )
        .await
        .expect("db");
        let vault = CredentialVault::generate().expect("vault");
        let repo = NotificationChannelRepo::new(db.pool().clone(), vault);
        for index in 0..128 {
            repo.create(&NewNotificationChannel {
                name: format!("channel-{index}"),
                kind: NotificationKind::Telegram,
                config: json!({"bot_token": "token", "chat_id": "42"}),
                events: Vec::new(),
                enabled: false,
            })
            .await
            .expect("within cap");
        }
        let error = repo
            .create(&NewNotificationChannel {
                name: "overflow".to_owned(),
                kind: NotificationKind::Telegram,
                config: json!({"bot_token": "token", "chat_id": "42"}),
                events: Vec::new(),
                enabled: false,
            })
            .await
            .expect_err("cap enforced");
        assert!(matches!(error, crate::StorageError::Conflict(_)));
        db.close().await;
    }
}
