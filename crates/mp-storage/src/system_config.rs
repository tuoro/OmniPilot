use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::StorageError;

/// 系统配置键值仓储，对应上游 `systemconfig` 表。
#[derive(Debug, Clone)]
pub struct SystemConfigRepo {
    pool: SqlitePool,
}

impl SystemConfigRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// 按配置键读取 JSON 值；键不存在返回 `None`，显式存储的 JSON `null` 返回 `Some(Value::Null)`。
    pub async fn get(&self, key: &str) -> Result<Option<Value>, StorageError> {
        let raw: Option<Option<String>> =
            sqlx::query_scalar("SELECT value FROM systemconfig WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        match raw {
            None => Ok(None),
            Some(None) => Ok(Some(Value::Null)),
            Some(Some(text)) => serde_json::from_str(&text).map(Some).map_err(|error| {
                StorageError::InvalidData(format!("invalid config JSON: {error}"))
            }),
        }
    }

    /// 写入或覆盖指定键的 JSON 值。
    pub async fn set(&self, key: &str, value: &Value) -> Result<(), StorageError> {
        let encoded = serde_json::to_string(value)
            .map_err(|error| StorageError::InvalidData(format!("invalid config JSON: {error}")))?;
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(encoded)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 删除指定键，返回是否确实删除了记录。
    pub async fn delete(&self, key: &str) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM systemconfig WHERE key = ?")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::SystemConfigRepo;
    use crate::database::Database;
    use crate::test_support::temp_dir;

    #[tokio::test]
    async fn set_get_overwrite_delete_round_trip() {
        let dir = temp_dir("systemconfig");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
            .await
            .expect("database initializes");
        let repo = SystemConfigRepo::new(database.pool().clone());
        assert_eq!(repo.get("SITE_NAME").await.expect("get works"), None);

        repo.set("SITE_NAME", &json!("OmniPilot"))
            .await
            .expect("set works");
        assert_eq!(
            repo.get("SITE_NAME").await.expect("get works"),
            Some(json!("OmniPilot"))
        );

        repo.set("SITE_NAME", &json!({"nested": [1, true, null]}))
            .await
            .expect("overwrite works");
        assert_eq!(
            repo.get("SITE_NAME").await.expect("get works"),
            Some(json!({"nested": [1, true, null]}))
        );

        repo.set("NULLABLE", &serde_json::Value::Null)
            .await
            .expect("null set works");
        assert_eq!(
            repo.get("NULLABLE").await.expect("get works"),
            Some(serde_json::Value::Null)
        );

        assert!(repo.delete("SITE_NAME").await.expect("delete works"));
        assert!(!repo.delete("SITE_NAME").await.expect("delete works"));
        assert_eq!(repo.get("SITE_NAME").await.expect("get works"), None);
        database.close().await;
    }
}
