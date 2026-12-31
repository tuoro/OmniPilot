//! 外部 Webhook 仓储。
//!
//! `secret` 列通过 [`CredentialVault`] 以 `omnipilot:v1:webhooks:secret:{id}` 为
//! AAD 静态加密；API 只返回 `has_secret`，绝不回显明文。URL 校验拒绝 userinfo、
//! 控制字符与非 http(s) 协议；实际出站请求还会在 omni-clients 中执行 DNS-pinned
//! 公网地址校验与禁止重定向。

use std::fmt;

use serde_json::Value;
use url::Url;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::notification::validate_event_names;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const MAX_NAME_CHARS: usize = 64;
const MAX_URL_BYTES: usize = 2_048;
const MAX_SECRET_BYTES: usize = 4_096;
const MAX_WEBHOOKS: usize = 128;
/// Webhook 超时秒数下限。
pub const MIN_WEBHOOK_TIMEOUT_SECS: i64 = 1;
/// Webhook 超时秒数上限。
pub const MAX_WEBHOOK_TIMEOUT_SECS: i64 = 30;

/// Webhook 记录（`secret` 为已解密明文，不参与序列化）。
#[derive(Clone)]
pub struct WebhookRecord {
    /// 主键。
    pub id: i64,
    /// 唯一名称。
    pub name: String,
    /// 目标 URL（可能含查询参数凭据，API 层需脱敏输出）。
    pub url: String,
    /// 已解密签名密钥。
    pub secret: Option<String>,
    /// 订阅的事件名列表；空表示全部事件。
    pub events: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 请求超时（秒，1..=30）。
    pub timeout_secs: i64,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl fmt::Debug for WebhookRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebhookRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &omni_core::REDACTED)
            .field("secret", &self.secret.as_ref().map(|_| omni_core::REDACTED))
            .field("events", &self.events)
            .field("enabled", &self.enabled)
            .field("timeout_secs", &self.timeout_secs)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 创建 Webhook 输入。
#[derive(Debug, Clone)]
pub struct NewWebhook {
    /// 名称。
    pub name: String,
    /// 目标 URL。
    pub url: String,
    /// 可选签名密钥。
    pub secret: Option<String>,
    /// 事件过滤列表。
    pub events: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 超时秒数。
    pub timeout_secs: i64,
}

/// Webhook 部分更新补丁。
///
/// `secret` 使用双 `Option`：`None` 保持原值，`Some(None)` 清除密钥，
/// `Some(Some(value))` 写入新密钥。
#[derive(Debug, Clone, Default)]
pub struct WebhookPatch {
    /// 新名称。
    pub name: Option<String>,
    /// 新 URL。
    pub url: Option<String>,
    /// 新密钥或显式清除。
    pub secret: Option<Option<String>>,
    /// 新事件过滤列表。
    pub events: Option<Vec<String>>,
    /// 新启用状态。
    pub enabled: Option<bool>,
    /// 新超时秒数。
    pub timeout_secs: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct WebhookRow {
    id: i64,
    name: String,
    url: String,
    secret: Option<String>,
    events_json: String,
    enabled: bool,
    timeout_secs: i64,
    created_at: i64,
    updated_at: i64,
}

const WEBHOOK_COLUMNS: &str =
    "id, name, url, secret, events_json, enabled, timeout_secs, created_at, updated_at";

fn validate_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "webhook name must be 1..={MAX_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "webhook name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// 校验外部 Webhook URL（允许查询串，但禁止 userinfo/控制字符/非 http(s)）。
pub fn validate_webhook_url(raw: &str) -> Result<String, StorageError> {
    if raw.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "webhook url must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err(StorageError::InvalidData(format!(
            "webhook url must be 1..={MAX_URL_BYTES} bytes"
        )));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|error| StorageError::InvalidData(format!("invalid webhook url: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(StorageError::InvalidData(
            "webhook url scheme must be http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(StorageError::InvalidData(
            "webhook url must include a host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(StorageError::InvalidData(
            "webhook url must not contain userinfo".to_owned(),
        ));
    }
    let authority = trimmed
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(StorageError::InvalidData(
            "webhook url must not contain userinfo".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_secret(raw: &str) -> Result<Option<String>, StorageError> {
    if raw.len() > MAX_SECRET_BYTES {
        return Err(StorageError::InvalidData(format!(
            "webhook secret cannot exceed {MAX_SECRET_BYTES} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "webhook secret must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

fn map_unique_conflict(error: sqlx::Error) -> StorageError {
    if error
        .as_database_error()
        .is_some_and(|database| database.is_unique_violation())
    {
        StorageError::Conflict("webhook name already exists".to_owned())
    } else {
        StorageError::Database(error)
    }
}

fn parse_row(row: WebhookRow, vault: &CredentialVault) -> Result<WebhookRecord, StorageError> {
    if !row.url.starts_with(CIPHERTEXT_PREFIX) {
        return Err(StorageError::Encryption(format!(
            "webhook {} url is not encrypted",
            row.id
        )));
    }
    let url = vault.decrypt_field("webhooks", "url", row.id, &row.url)?;
    let secret = match row.secret.as_deref() {
        None => None,
        Some(raw) => {
            if !raw.starts_with(CIPHERTEXT_PREFIX) {
                return Err(StorageError::Encryption(format!(
                    "webhook {} secret is not encrypted",
                    row.id
                )));
            }
            Some(vault.decrypt_field("webhooks", "secret", row.id, raw)?)
        }
    };
    let events: Vec<String> = serde_json::from_str(&row.events_json)
        .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
    Ok(WebhookRecord {
        id: row.id,
        name: row.name,
        url,
        secret,
        events,
        enabled: row.enabled,
        timeout_secs: row
            .timeout_secs
            .clamp(MIN_WEBHOOK_TIMEOUT_SECS, MAX_WEBHOOK_TIMEOUT_SECS),
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

/// Webhook 仓储。
#[derive(Debug, Clone)]
pub struct WebhookRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl WebhookRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 创建 Webhook；名称重复（不区分大小写）返回 [`StorageError::Conflict`]。
    pub async fn create(&self, input: &NewWebhook) -> Result<WebhookRecord, StorageError> {
        let name = validate_name(&input.name)?;
        let url = validate_webhook_url(&input.url)?;
        let secret = match input.secret.as_deref() {
            Some(raw) => validate_secret(raw)?,
            None => None,
        };
        let events = validate_event_names(&input.events)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM webhooks")
            .fetch_one(&mut *transaction)
            .await?;
        if existing >= i64::try_from(MAX_WEBHOOKS).unwrap_or(i64::MAX) {
            transaction.rollback().await?;
            return Err(StorageError::Conflict("webhook limit reached".to_owned()));
        }
        let events_json = serde_json::to_string(&events)
            .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
        let timeout_secs = input
            .timeout_secs
            .clamp(MIN_WEBHOOK_TIMEOUT_SECS, MAX_WEBHOOK_TIMEOUT_SECS);
        let now = unix_now();
        let result = sqlx::query(
            "INSERT INTO webhooks \
             (name, url, secret, events_json, enabled, timeout_secs, created_at, updated_at) \
             VALUES (?, '', NULL, ?, ?, ?, ?, ?)",
        )
        .bind(&name)
        .bind(&events_json)
        .bind(input.enabled)
        .bind(timeout_secs)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(map_unique_conflict)?;
        let id = result.last_insert_rowid();
        let url_cipher = self.vault.encrypt_field("webhooks", "url", id, &url)?;
        sqlx::query("UPDATE webhooks SET url = ? WHERE id = ?")
            .bind(&url_cipher)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        if let Some(secret) = secret {
            let cipher = self
                .vault
                .encrypt_field("webhooks", "secret", id, &secret)?;
            sqlx::query("UPDATE webhooks SET secret = ? WHERE id = ?")
                .bind(&cipher)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
        }
        let sql = format!("SELECT {WEBHOOK_COLUMNS} FROM webhooks WHERE id = ?");
        let row = sqlx::query_as::<_, WebhookRow>(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = parse_row(row, &self.vault)?;
        transaction.commit().await?;
        Ok(record)
    }

    /// 列出全部 Webhook，按主键升序。
    pub async fn list_all(&self) -> Result<Vec<WebhookRecord>, StorageError> {
        let sql = format!("SELECT {WEBHOOK_COLUMNS} FROM webhooks ORDER BY id");
        let rows = sqlx::query_as::<_, WebhookRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter()
            .map(|row| parse_row(row, &self.vault))
            .collect()
    }

    /// 列出已启用的 Webhook。
    pub async fn list_enabled(&self) -> Result<Vec<WebhookRecord>, StorageError> {
        let sql = format!("SELECT {WEBHOOK_COLUMNS} FROM webhooks WHERE enabled = 1 ORDER BY id");
        let rows = sqlx::query_as::<_, WebhookRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter()
            .map(|row| parse_row(row, &self.vault))
            .collect()
    }

    /// 按主键查询 Webhook。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<WebhookRecord>, StorageError> {
        let sql = format!("SELECT {WEBHOOK_COLUMNS} FROM webhooks WHERE id = ?");
        let row = sqlx::query_as::<_, WebhookRow>(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.map(|row| parse_row(row, &self.vault)).transpose()
    }

    /// 部分更新 Webhook；密钥变更按当前行 AAD 重新加密。
    ///
    /// 读取当前行、合并补丁、写回与回读都在写池的 `BEGIN IMMEDIATE` 事务内完成，
    /// 并发更新不同字段时不会用陈旧快照覆盖彼此的修改。
    pub async fn update(
        &self,
        id: i64,
        patch: &WebhookPatch,
    ) -> Result<Option<WebhookRecord>, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = format!("SELECT {WEBHOOK_COLUMNS} FROM webhooks WHERE id = ?");
        let row = sqlx::query_as::<_, WebhookRow>(&sql)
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
        let url = match patch.url.as_deref() {
            Some(raw) => validate_webhook_url(raw)?,
            None => current.url.clone(),
        };
        let events = match &patch.events {
            Some(events) => validate_event_names(events)?,
            None => current.events.clone(),
        };
        let events_json = serde_json::to_string(&events)
            .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
        let enabled = patch.enabled.unwrap_or(current.enabled);
        let timeout_secs = patch
            .timeout_secs
            .unwrap_or(current.timeout_secs)
            .clamp(MIN_WEBHOOK_TIMEOUT_SECS, MAX_WEBHOOK_TIMEOUT_SECS);
        let url_cipher = self.vault.encrypt_field("webhooks", "url", id, &url)?;
        let secret_cipher = match &patch.secret {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => {
                let secret = validate_secret(raw)?;
                match secret {
                    None => Some(None),
                    Some(secret) => Some(Some(
                        self.vault
                            .encrypt_field("webhooks", "secret", id, &secret)?,
                    )),
                }
            }
        };
        let now = unix_now();
        match secret_cipher {
            Some(None) => {
                sqlx::query(
                    "UPDATE webhooks SET name = ?, url = ?, secret = NULL, events_json = ?, \
                     enabled = ?, timeout_secs = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&name)
                .bind(&url_cipher)
                .bind(&events_json)
                .bind(enabled)
                .bind(timeout_secs)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await
                .map_err(map_unique_conflict)?;
            }
            Some(Some(cipher)) => {
                sqlx::query(
                    "UPDATE webhooks SET name = ?, url = ?, secret = ?, events_json = ?, \
                     enabled = ?, timeout_secs = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&name)
                .bind(&url_cipher)
                .bind(&cipher)
                .bind(&events_json)
                .bind(enabled)
                .bind(timeout_secs)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await
                .map_err(map_unique_conflict)?;
            }
            None => {
                sqlx::query(
                    "UPDATE webhooks SET name = ?, url = ?, events_json = ?, enabled = ?, \
                     timeout_secs = ?, updated_at = ? WHERE id = ?",
                )
                .bind(&name)
                .bind(&url_cipher)
                .bind(&events_json)
                .bind(enabled)
                .bind(timeout_secs)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await
                .map_err(map_unique_conflict)?;
            }
        }
        let row = sqlx::query_as::<_, WebhookRow>(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = parse_row(row, &self.vault)?;
        transaction.commit().await?;
        Ok(Some(record))
    }

    /// 删除 Webhook。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM webhooks WHERE id = ?")
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 将 JSON 值解析为事件过滤列表（供 API 边界复用）。
    pub fn parse_events_json(value: &Value) -> Result<Vec<String>, StorageError> {
        let events: Vec<String> = serde_json::from_value(value.clone())
            .map_err(|error| StorageError::InvalidData(format!("invalid events JSON: {error}")))?;
        validate_event_names(&events)
    }
}

#[cfg(test)]
mod tests {
    use super::{NewWebhook, WebhookPatch, WebhookRepo};
    use crate::database::Database;
    use crate::test_support::temp_dir;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    #[tokio::test]
    async fn webhook_secret_is_encrypted_and_clearable() {
        let dir = temp_dir("webhooks");
        let db = Database::init(
            &format!("sqlite://{}", dir.path().join("omnipilot.db").display()),
            1,
        )
        .await
        .expect("db");
        let vault = CredentialVault::generate().expect("vault");
        let repo = WebhookRepo::new(db.pool().clone(), vault);
        let created = repo
            .create(&NewWebhook {
                name: "ops".to_owned(),
                url: "https://example.com/hook?token=url-secret".to_owned(),
                secret: Some("signing-secret".to_owned()),
                events: vec!["transfer_completed".to_owned()],
                enabled: true,
                timeout_secs: 100,
            })
            .await
            .expect("create");
        assert_eq!(created.timeout_secs, 30);
        assert_eq!(created.secret.as_deref(), Some("signing-secret"));
        let raw: String = sqlx::query_scalar("SELECT secret FROM webhooks WHERE id = ?")
            .bind(created.id)
            .fetch_one(db.pool())
            .await
            .expect("raw");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("signing-secret"));
        let cleared = repo
            .update(
                created.id,
                &WebhookPatch {
                    secret: Some(None),
                    ..WebhookPatch::default()
                },
            )
            .await
            .expect("update")
            .expect("present");
        assert!(cleared.secret.is_none());
        let raw_url: String = sqlx::query_scalar("SELECT url FROM webhooks WHERE id = ?")
            .bind(created.id)
            .fetch_one(db.pool())
            .await
            .expect("raw url");
        assert!(raw_url.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw_url.contains("url-secret"));
        db.close().await;
    }

    #[tokio::test]
    async fn webhook_cap_is_enforced() {
        let dir = temp_dir("webhook-cap");
        let db = Database::init(
            &format!("sqlite://{}", dir.path().join("omnipilot.db").display()),
            1,
        )
        .await
        .expect("db");
        let vault = CredentialVault::generate().expect("vault");
        let repo = WebhookRepo::new(db.pool().clone(), vault);
        for index in 0..128 {
            repo.create(&NewWebhook {
                name: format!("hook-{index}"),
                url: "https://example.com/hook".to_owned(),
                secret: None,
                events: Vec::new(),
                enabled: false,
                timeout_secs: 5,
            })
            .await
            .expect("within cap");
        }
        let error = repo
            .create(&NewWebhook {
                name: "overflow".to_owned(),
                url: "https://example.com/hook".to_owned(),
                secret: None,
                events: Vec::new(),
                enabled: false,
                timeout_secs: 5,
            })
            .await
            .expect_err("cap enforced");
        assert!(matches!(error, crate::StorageError::Conflict(_)));
        db.close().await;
    }
}
