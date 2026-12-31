use crate::database::DbPools;
use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};
use serde_json::Value;

/// 显式公开、允许明文存储的非敏感系统设置键白名单。
///
/// 未列入白名单的任何规范小写点分键都按敏感凭据处理，默认 AEAD 加密。
pub const PUBLIC_SETTING_KEYS: &[&str] = &[
    "tmdb.base_url",
    "tmdb.language",
    "douban.enabled",
    "douban.base_url",
    "cookiecloud.host",
    "cookiecloud.blacklist",
];

/// 判断系统设置键是否属于公开非敏感白名单。
#[must_use]
pub fn is_public_setting_key(key: &str) -> bool {
    PUBLIC_SETTING_KEYS.contains(&key)
}

/// 判断系统设置键是否敏感；除公开白名单外默认全部敏感。
#[must_use]
pub fn is_sensitive_setting_key(key: &str) -> bool {
    !is_public_setting_key(key)
}

/// 校验设置键是否为规范小写点分键名。
pub fn validate_setting_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.len() > 128 {
        return Err("设置键长度须为 1 至 128 字节".to_owned());
    }
    if !key.contains('.') {
        return Err("设置键必须为点分命名空间".to_owned());
    }
    for segment in key.split('.') {
        if segment.is_empty() {
            return Err("设置键不能包含空段".to_owned());
        }
        if !segment.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        }) {
            return Err("设置键仅允许小写字母、数字、下划线、连字符与点".to_owned());
        }
    }
    Ok(())
}

fn ensure_setting_key(key: &str) -> Result<(), StorageError> {
    validate_setting_key(key).map_err(StorageError::InvalidData)
}

/// 系统设置键值仓储，对应 `system_settings` 表。
///
/// 敏感键的 JSON 值在落盘前由 [`CredentialVault`] 以
/// `omnipilot:v1:system_settings:value:{key}` 为 AAD 透明加密；读取时透明解密。
#[derive(Debug, Clone)]
pub struct SystemSettingsRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl SystemSettingsRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 按设置键读取 JSON 值；键不存在返回 `None`，显式存储的 JSON `null` 返回 `Some(Value::Null)`。
    ///
    /// 敏感键若发现未加密明文或解密失败，严格 fail-closed 返回
    /// [`StorageError::Encryption`]。
    pub async fn get(&self, key: &str) -> Result<Option<Value>, StorageError> {
        ensure_setting_key(key)?;
        let row: Option<Option<String>> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = ?")
                .bind(key)
                .fetch_optional(self.pools.read())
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

    /// 列出所有已存在的设置键（按字典序，不解密、不解析 JSON）。
    pub async fn list_keys(&self) -> Result<Vec<String>, StorageError> {
        let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM system_settings ORDER BY key")
            .fetch_all(self.pools.read())
            .await?;
        Ok(keys)
    }

    /// 判断设置键是否存在（仅 `SELECT 1`，不解密、不解析 JSON）。
    ///
    /// 用于删除判定与覆盖写自愈：旧值损坏时仍可确认行存在并继续修复。
    pub async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        ensure_setting_key(key)?;
        let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM system_settings WHERE key = ?")
            .bind(key)
            .fetch_optional(self.pools.read())
            .await?;
        Ok(row.is_some())
    }

    /// 写入或覆盖指定键的 JSON 值；敏感键透明加密后落盘。
    pub async fn set(&self, key: &str, value: &Value) -> Result<(), StorageError> {
        ensure_setting_key(key)?;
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
        .execute(self.pools.write())
        .await?;
        Ok(())
    }

    /// 删除指定键，返回是否确实删除了记录。
    pub async fn delete(&self, key: &str) -> Result<bool, StorageError> {
        ensure_setting_key(key)?;
        let result = sqlx::query("DELETE FROM system_settings WHERE key = ?")
            .bind(key)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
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
        assert!(
            repo.exists("tmdb.api_key").await.expect("exists works"),
            "corrupt row must still be detectable without decryption"
        );
        assert!(
            !repo.exists("tmdb.missing").await.expect("exists works"),
            "absent key must report false"
        );
        assert!(
            repo.delete("tmdb.api_key")
                .await
                .expect("delete works on corrupt row")
        );
        assert!(
            !repo.exists("tmdb.api_key").await.expect("exists works"),
            "deleted key must report false"
        );
        database.close().await;
    }
}
