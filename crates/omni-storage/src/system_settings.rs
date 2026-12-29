use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

/// 所有需要 AEAD 静态加密的系统设置键。
pub const SENSITIVE_SETTING_KEYS: &[&str] = &[
    "auth.api_token",
    "tmdb.api_key",
    "tmdb.bearer_token",
    "cookiecloud.key",
    "cookiecloud.password",
    // 迁移前的历史兼容键；0004 会映射到新命名，保留在列表中以覆盖未迁移/外部写入。
    "API_TOKEN",
    "TMDB_API_KEY",
    "TMDB_API_TOKEN",
    "COOKIECLOUD_KEY",
    "COOKIECLOUD_PASSWORD",
];

/// 判断系统设置键是否为敏感凭据。
#[must_use]
pub fn is_sensitive_setting_key(key: &str) -> bool {
    SENSITIVE_SETTING_KEYS.contains(&key)
}

/// 系统设置键值仓储，对应 `system_settings` 表。
///
/// 敏感键的 JSON 值在落盘前由 [`CredentialVault`] 以
/// `omnipilot:v1:system_settings:value:{key}` 为 AAD 透明加密；读取时透明解密。
#[derive(Debug, Clone)]
pub struct SystemSettingsRepo {
    pool: SqlitePool,
    vault: CredentialVault,
}

impl SystemSettingsRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool, vault: CredentialVault) -> Self {
        Self { pool, vault }
    }

    /// 按设置键读取 JSON 值；键不存在返回 `None`，显式存储的 JSON `null` 返回 `Some(Value::Null)`。
    ///
    /// 敏感键若发现未加密明文或解密失败，严格 fail-closed 返回
    /// [`StorageError::Encryption`]。
    pub async fn get(&self, key: &str) -> Result<Option<Value>, StorageError> {
        let row: Option<Option<String>> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        match row {
            None => Ok(None),
            Some(None) => Ok(Some(Value::Null)),
            Some(Some(raw)) => {
                let json = if is_sensitive_setting_key(key) {
                    if !raw.starts_with(CIPHERTEXT_PREFIX) {
                        return Err(StorageError::Encryption(format!(
                            "sensitive setting {key} is not encrypted"
                        )));
                    }
                    self.vault
                        .decrypt_field("system_settings", "value", key, &raw)?
                } else {
                    raw
                };
                serde_json::from_str(&json).map(Some).map_err(|error| {
                    StorageError::InvalidData(format!("invalid setting JSON for {key}: {error}"))
                })
            }
        }
    }

    /// 写入或覆盖指定键的 JSON 值；敏感键透明加密后落盘。
    pub async fn set(&self, key: &str, value: &Value) -> Result<(), StorageError> {
        let stored = if is_sensitive_setting_key(key) {
            if value.is_null() {
                None
            } else {
                let encoded = serde_json::to_string(value).map_err(|error| {
                    StorageError::InvalidData(format!("invalid setting JSON: {error}"))
                })?;
                Some(
                    self.vault
                        .encrypt_field("system_settings", "value", key, &encoded)?,
                )
            }
        } else {
            Some(serde_json::to_string(value).map_err(|error| {
                StorageError::InvalidData(format!("invalid setting JSON: {error}"))
            })?)
        };
        sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(stored)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 删除指定键，返回是否确实删除了记录。
    pub async fn delete(&self, key: &str) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM system_settings WHERE key = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 返回敏感键是否已配置且值非 null（不泄露明文）。
    pub async fn is_configured(&self, key: &str) -> Result<bool, StorageError> {
        Ok(matches!(self.get(key).await?, Some(value) if !value.is_null()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{SystemSettingsRepo, is_sensitive_setting_key};
    use crate::database::Database;
    use crate::error::StorageError;
    use crate::test_support::temp_dir;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    #[tokio::test]
    async fn set_get_overwrite_delete_round_trip() {
        let dir = temp_dir("system-settings");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("database initializes");
        let repo = SystemSettingsRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        assert_eq!(repo.get("tmdb.language").await.expect("get works"), None);

        repo.set("tmdb.language", &json!("zh-CN"))
            .await
            .expect("set works");
        assert_eq!(
            repo.get("tmdb.language").await.expect("get works"),
            Some(json!("zh-CN"))
        );

        repo.set("tmdb.language", &json!({"nested": [1, true, null]}))
            .await
            .expect("overwrite works");
        assert_eq!(
            repo.get("tmdb.language").await.expect("get works"),
            Some(json!({"nested": [1, true, null]}))
        );

        repo.set("douban.enabled", &serde_json::Value::Null)
            .await
            .expect("null set works");
        assert_eq!(
            repo.get("douban.enabled").await.expect("get works"),
            Some(serde_json::Value::Null)
        );

        assert!(repo.delete("tmdb.language").await.expect("delete works"));
        assert!(!repo.delete("tmdb.language").await.expect("delete works"));
        assert_eq!(repo.get("tmdb.language").await.expect("get works"), None);
        database.close().await;
    }

    #[tokio::test]
    async fn sensitive_values_are_encrypted_and_tamper_fails_closed() {
        let dir = temp_dir("system-settings-sensitive");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("database initializes");
        let vault = CredentialVault::generate().expect("vault");
        let repo = SystemSettingsRepo::new(database.pool().clone(), vault.clone());
        assert!(is_sensitive_setting_key("tmdb.api_key"));
        assert!(is_sensitive_setting_key("cookiecloud.password"));
        assert!(!is_sensitive_setting_key("tmdb.language"));

        repo.set("tmdb.api_key", &json!("plain-api-key-secret"))
            .await
            .expect("sensitive set works");
        let raw: String =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.api_key'")
                .fetch_one(database.pool())
                .await
                .expect("raw value is readable");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("plain-api-key-secret"));
        assert_eq!(
            repo.get("tmdb.api_key").await.expect("get works"),
            Some(json!("plain-api-key-secret"))
        );

        sqlx::query("UPDATE system_settings SET value = ? WHERE key = 'tmdb.api_key'")
            .bind("plain-api-key-secret")
            .execute(database.pool())
            .await
            .expect("tamper works");
        assert!(matches!(
            repo.get("tmdb.api_key").await,
            Err(StorageError::Encryption(_))
        ));
        database.close().await;
    }
}
