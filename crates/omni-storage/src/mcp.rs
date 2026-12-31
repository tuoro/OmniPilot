//! MCP API Key 与调用审计仓储。
//!
//! 密钥表只保存 `key_prefix` 与 `SHA-256(raw_key)`，不保存任何明文；审计表写入时
//! 在同一个事务内按硬上限裁剪旧日志，避免无限增长。

use serde::{Deserialize, Serialize};

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

/// 审计日志默认保留的最大行数；写入新行时自动裁剪更旧的记录。
pub const MCP_AUDIT_MAX_ROWS: usize = 5000;
/// 已认证请求审计的保留上限。
pub const MCP_AUDIT_AUTH_MAX_ROWS: usize = 4500;
/// 未认证请求审计的保留上限；匿名洪水绝不能淘汰已认证审计。
pub const MCP_AUDIT_ANON_MAX_ROWS: usize = 500;
const MAX_NAME_CHARS: usize = 128;
const MAX_PREFIX_BYTES: usize = 64;
const MAX_HASH_BYTES: usize = 128;
const MAX_SCOPES: usize = 32;
const MAX_SCOPE_BYTES: usize = 64;
const MAX_KEYS_PER_USER: usize = 64;

/// MCP API Key 记录（`key_hash` 永不参与序列化输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpApiKeyRecord {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub user_id: i64,
    /// 用户可读名称。
    pub name: String,
    /// 明文密钥的固定前缀，仅用于展示与识别。
    pub key_prefix: String,
    /// `SHA-256(raw_key)` 的十六进制摘要；仅用于常量时间校验，不对外输出。
    #[serde(skip_serializing)]
    pub key_hash: String,
    /// 已授予的 Scope 字符串列表（解析为强类型枚举由调用方完成）。
    pub scopes: Vec<String>,
    /// 是否启用。
    pub is_active: bool,
    /// 过期时间（Unix 秒，`None` 永不过期）。
    pub expires_at: Option<i64>,
    /// 最近一次成功认证时间（Unix 秒）。
    pub last_used_at: Option<i64>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建 MCP API Key 的输入。
#[derive(Debug, Clone)]
pub struct NewMcpApiKey {
    /// 所属用户。
    pub user_id: i64,
    /// 名称。
    pub name: String,
    /// 密钥前缀。
    pub key_prefix: String,
    /// SHA-256 十六进制摘要。
    pub key_hash: String,
    /// Scope 列表。
    pub scopes: Vec<String>,
    /// 过期时间（Unix 秒）。
    pub expires_at: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct McpApiKeyRow {
    id: i64,
    user_id: i64,
    name: String,
    key_prefix: String,
    key_hash: String,
    scopes_json: String,
    is_active: bool,
    expires_at: Option<i64>,
    last_used_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

const KEY_COLUMNS: &str = "id, user_id, name, key_prefix, key_hash, scopes_json, is_active, \
                           expires_at, last_used_at, created_at, updated_at";

fn parse_key_row(row: McpApiKeyRow) -> Result<McpApiKeyRecord, StorageError> {
    let scopes: Vec<String> = serde_json::from_str(&row.scopes_json)
        .map_err(|error| StorageError::InvalidData(format!("invalid mcp scopes JSON: {error}")))?;
    Ok(McpApiKeyRecord {
        id: row.id,
        user_id: row.user_id,
        name: row.name,
        key_prefix: row.key_prefix,
        key_hash: row.key_hash,
        scopes,
        is_active: row.is_active,
        expires_at: row.expires_at,
        last_used_at: row.last_used_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn validate_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "mcp key name must be 1..={MAX_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "mcp key name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_scopes(scopes: &[String]) -> Result<(), StorageError> {
    if scopes.is_empty() || scopes.len() > MAX_SCOPES {
        return Err(StorageError::InvalidData(format!(
            "mcp key must have 1..={MAX_SCOPES} scopes"
        )));
    }
    for scope in scopes {
        if scope.is_empty()
            || scope.len() > MAX_SCOPE_BYTES
            || !scope
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b':' || byte == b'_')
        {
            return Err(StorageError::InvalidData(
                "mcp scope must be lowercase scope:name".to_owned(),
            ));
        }
    }
    Ok(())
}

fn map_unique_conflict(error: sqlx::Error) -> StorageError {
    if error
        .as_database_error()
        .is_some_and(|database| database.is_unique_violation())
    {
        StorageError::Conflict("mcp key hash already exists".to_owned())
    } else {
        StorageError::Database(error)
    }
}

/// MCP API Key 仓储。
#[derive(Debug, Clone)]
pub struct McpApiKeyRepo {
    pools: DbPools,
}

impl McpApiKeyRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 创建 API Key；哈希重复时返回 [`StorageError::Conflict`]。
    pub async fn create(&self, input: &NewMcpApiKey) -> Result<McpApiKeyRecord, StorageError> {
        let name = validate_name(&input.name)?;
        if input.key_prefix.is_empty() || input.key_prefix.len() > MAX_PREFIX_BYTES {
            return Err(StorageError::InvalidData(
                "mcp key prefix is invalid".to_owned(),
            ));
        }
        if input.key_hash.is_empty() || input.key_hash.len() > MAX_HASH_BYTES {
            return Err(StorageError::InvalidData(
                "mcp key hash is invalid".to_owned(),
            ));
        }
        validate_scopes(&input.scopes)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mcp_api_keys WHERE user_id = ?")
                .bind(input.user_id)
                .fetch_one(&mut *transaction)
                .await?;
        if existing >= i64::try_from(MAX_KEYS_PER_USER).unwrap_or(i64::MAX) {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(
                "mcp key limit per user reached".to_owned(),
            ));
        }
        let scopes_json = serde_json::to_string(&input.scopes)
            .map_err(|error| StorageError::InvalidData(format!("invalid scopes JSON: {error}")))?;
        let now = unix_now();
        let result = sqlx::query(
            "INSERT INTO mcp_api_keys \
             (user_id, name, key_prefix, key_hash, scopes_json, is_active, expires_at, last_used_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, NULL, ?, ?)",
        )
        .bind(input.user_id)
        .bind(&name)
        .bind(&input.key_prefix)
        .bind(&input.key_hash)
        .bind(&scopes_json)
        .bind(input.expires_at)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(map_unique_conflict)?;
        let id = result.last_insert_rowid();
        let sql = format!("SELECT {KEY_COLUMNS} FROM mcp_api_keys WHERE id = ?");
        let row = sqlx::query_as::<_, McpApiKeyRow>(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let record = parse_key_row(row)?;
        transaction.commit().await?;
        Ok(record)
    }

    /// 列出指定用户的全部 Key，按主键倒序。
    pub async fn list_for_user(&self, user_id: i64) -> Result<Vec<McpApiKeyRecord>, StorageError> {
        let sql =
            format!("SELECT {KEY_COLUMNS} FROM mcp_api_keys WHERE user_id = ? ORDER BY id DESC");
        let rows = sqlx::query_as::<_, McpApiKeyRow>(&sql)
            .bind(user_id)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter().map(parse_key_row).collect()
    }

    /// 列出全部 Key，按主键倒序（仅超级管理员使用）。
    pub async fn list_all(&self) -> Result<Vec<McpApiKeyRecord>, StorageError> {
        let sql = format!("SELECT {KEY_COLUMNS} FROM mcp_api_keys ORDER BY id DESC");
        let rows = sqlx::query_as::<_, McpApiKeyRow>(&sql)
            .fetch_all(self.pools.read())
            .await?;
        rows.into_iter().map(parse_key_row).collect()
    }

    /// 按主键查询 Key。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<McpApiKeyRecord>, StorageError> {
        let sql = format!("SELECT {KEY_COLUMNS} FROM mcp_api_keys WHERE id = ?");
        let row = sqlx::query_as::<_, McpApiKeyRow>(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.map(parse_key_row).transpose()
    }

    /// 按哈希摘要查询 Key（调用方必须再执行常量时间摘要比对）。
    pub async fn find_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<McpApiKeyRecord>, StorageError> {
        let sql = format!("SELECT {KEY_COLUMNS} FROM mcp_api_keys WHERE key_hash = ?");
        let row = sqlx::query_as::<_, McpApiKeyRow>(&sql)
            .bind(key_hash)
            .fetch_optional(self.pools.read())
            .await?;
        row.map(parse_key_row).transpose()
    }

    /// 更新最近使用时间；不改变 `updated_at` 语义。
    pub async fn touch_last_used(&self, id: i64, now: i64) -> Result<(), StorageError> {
        sqlx::query("UPDATE mcp_api_keys SET last_used_at = ? WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(())
    }

    /// 删除 Key；`owner = Some(user_id)` 时只允许删除该用户自己的 Key。
    pub async fn delete_owned(&self, id: i64, owner: Option<i64>) -> Result<bool, StorageError> {
        let result = match owner {
            Some(user_id) => {
                sqlx::query("DELETE FROM mcp_api_keys WHERE id = ? AND user_id = ?")
                    .bind(id)
                    .bind(user_id)
                    .execute(self.pools.write())
                    .await?
            }
            None => {
                sqlx::query("DELETE FROM mcp_api_keys WHERE id = ?")
                    .bind(id)
                    .execute(self.pools.write())
                    .await?
            }
        };
        Ok(result.rows_affected() > 0)
    }
}

/// MCP 审计日志记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct McpAuditRecord {
    /// 主键。
    pub id: i64,
    /// 关联 Key（Key 被删除后为 `None`）。
    pub key_id: Option<i64>,
    /// 关联用户（用户被删除后为 `None`）。
    pub user_id: Option<i64>,
    /// JSON-RPC 方法名或认证阶段标记。
    pub method: String,
    /// 工具名（仅 `tools/call` 时提供）。
    pub tool_name: Option<String>,
    /// 结果状态：`ok` / `denied` / `error`。
    pub status: String,
    /// 机器可读错误码（成功时为 `None`）。
    pub error_code: Option<String>,
    /// 耗时毫秒。
    pub duration_ms: i64,
    /// 请求是否通过认证（配额隔离依据）。
    pub authenticated: bool,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
}

/// 写入审计日志的输入；绝不包含请求参数或任何凭据。
#[derive(Debug, Clone)]
pub struct NewMcpAuditLog {
    /// 关联 Key。
    pub key_id: Option<i64>,
    /// 关联用户。
    pub user_id: Option<i64>,
    /// 方法名。
    pub method: String,
    /// 工具名。
    pub tool_name: Option<String>,
    /// 状态（`ok` / `denied` / `error`）。
    pub status: String,
    /// 错误码。
    pub error_code: Option<String>,
    /// 耗时毫秒。
    pub duration_ms: i64,
    /// 请求是否通过认证。
    pub authenticated: bool,
}

fn bounded_field(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect()
}

/// MCP 审计日志仓储。
#[derive(Debug, Clone)]
pub struct McpAuditRepo {
    pools: DbPools,
    auth_max_rows: usize,
    anon_max_rows: usize,
}

impl McpAuditRepo {
    /// 使用默认上限（[`MCP_AUDIT_MAX_ROWS`]）构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self {
            pools: pool.into(),
            auth_max_rows: MCP_AUDIT_AUTH_MAX_ROWS,
            anon_max_rows: MCP_AUDIT_ANON_MAX_ROWS,
        }
    }

    /// 使用自定义保留行数构造仓储（仅用于测试与受控部署）；按 90%/10% 拆分
    /// 已认证/未认证配额，保证两类审计严格隔离。
    #[must_use]
    pub fn with_max_rows(pool: impl Into<DbPools>, max_rows: usize) -> Self {
        let max_rows = max_rows.max(1);
        let anon = if max_rows >= 2 {
            (max_rows / 10).max(1)
        } else {
            0
        };
        let auth = max_rows.saturating_sub(anon).max(1);
        Self {
            pools: pool.into(),
            auth_max_rows: auth,
            anon_max_rows: anon,
        }
    }

    /// 使用显式的已认证/未认证配额构造仓储（仅用于测试与受控部署）。
    #[must_use]
    pub fn with_limits(
        pool: impl Into<DbPools>,
        auth_max_rows: usize,
        anon_max_rows: usize,
    ) -> Self {
        Self {
            pools: pool.into(),
            auth_max_rows,
            anon_max_rows,
        }
    }

    /// 写入审计日志并在同一事务内裁剪超过上限的旧记录。
    ///
    /// `method` 会清理控制字符；清理后为空回退为 `unknown`，绝不因畸形方法名丢弃审计。
    /// 若 `key_id` 外键因并发删除 Key 而失败，自动降级 `key_id = None` 重试一次。
    pub async fn insert(&self, entry: &NewMcpAuditLog) -> Result<McpAuditRecord, StorageError> {
        let status = entry.status.as_str();
        if !matches!(status, "ok" | "denied" | "error") {
            return Err(StorageError::InvalidData(
                "mcp audit status must be ok/denied/error".to_owned(),
            ));
        }
        let method = {
            let cleaned = bounded_field(&entry.method, 64);
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                "unknown".to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        let tool_name = entry
            .tool_name
            .as_deref()
            .map(|value| bounded_field(value, 128))
            .filter(|value| !value.is_empty());
        let error_code = entry
            .error_code
            .as_deref()
            .map(|value| bounded_field(value, 64))
            .filter(|value| !value.is_empty());
        let duration_ms = entry.duration_ms.max(0);
        let now = unix_now();
        let mut key_id = entry.key_id;
        let mut user_id = entry.user_id;
        let result = loop {
            match self
                .insert_once(
                    entry,
                    key_id,
                    user_id,
                    &method,
                    tool_name.as_deref(),
                    status,
                    error_code.as_deref(),
                    duration_ms,
                    now,
                )
                .await
            {
                Ok(result) => break result,
                Err(_error) if key_id.is_some() => {
                    key_id = None;
                    continue;
                }
                Err(_error) if user_id.is_some() => {
                    user_id = None;
                    continue;
                }
                Err(error) => return Err(error),
            }
        };
        Ok(McpAuditRecord {
            id: result,
            key_id,
            user_id,
            method,
            tool_name,
            status: status.to_owned(),
            error_code,
            duration_ms,
            authenticated: entry.authenticated,
            created_at: now,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_once(
        &self,
        entry: &NewMcpAuditLog,
        key_id: Option<i64>,
        user_id: Option<i64>,
        method: &str,
        tool_name: Option<&str>,
        status: &str,
        error_code: Option<&str>,
        duration_ms: i64,
        now: i64,
    ) -> Result<i64, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "INSERT INTO mcp_audit_logs \
             (key_id, user_id, method, tool_name, status, error_code, duration_ms, authenticated, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(key_id)
        .bind(user_id)
        .bind(method)
        .bind(tool_name)
        .bind(status)
        .bind(error_code)
        .bind(duration_ms)
        .bind(entry.authenticated)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        let id = result.last_insert_rowid();
        let auth_keep = i64::try_from(self.auth_max_rows).unwrap_or(i64::MAX);
        let anon_keep = i64::try_from(self.anon_max_rows).unwrap_or(i64::MAX);
        for (authenticated, keep) in [(true, auth_keep), (false, anon_keep)] {
            if keep <= 0 {
                sqlx::query("DELETE FROM mcp_audit_logs WHERE authenticated = ?")
                    .bind(authenticated)
                    .execute(&mut *transaction)
                    .await?;
            } else {
                sqlx::query(
                    "DELETE FROM mcp_audit_logs \
                     WHERE authenticated = ? AND id NOT IN ( \
                         SELECT id FROM mcp_audit_logs \
                         WHERE authenticated = ? ORDER BY id DESC LIMIT ? \
                     )",
                )
                .bind(authenticated)
                .bind(authenticated)
                .bind(keep)
                .execute(&mut *transaction)
                .await?;
            }
        }
        transaction.commit().await?;
        Ok(id)
    }

    /// 按 1-based 分页列出审计日志，按主键倒序。
    ///
    /// `user_filter = Some(user_id)` 时只返回该用户的记录；`None` 返回全部。
    pub async fn list_page(
        &self,
        user_filter: Option<i64>,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<McpAuditRecord>, u64), StorageError> {
        let page = page.max(1);
        let page_size = page_size.clamp(1, 200);
        let offset = i64::from(page.saturating_sub(1)) * i64::from(page_size);
        let limit = i64::from(page_size);
        let (total, rows) = match user_filter {
            Some(user_id) => {
                let total: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM mcp_audit_logs WHERE user_id = ?")
                        .bind(user_id)
                        .fetch_one(self.pools.read())
                        .await?;
                let rows = sqlx::query_as::<_, McpAuditRecord>(
                    "SELECT id, key_id, user_id, method, tool_name, status, error_code, \
                     duration_ms, authenticated, created_at FROM mcp_audit_logs WHERE user_id = ? \
                     ORDER BY id DESC LIMIT ? OFFSET ?",
                )
                .bind(user_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(self.pools.read())
                .await?;
                (total, rows)
            }
            None => {
                let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mcp_audit_logs")
                    .fetch_one(self.pools.read())
                    .await?;
                let rows = sqlx::query_as::<_, McpAuditRecord>(
                    "SELECT id, key_id, user_id, method, tool_name, status, error_code, \
                     duration_ms, authenticated, created_at FROM mcp_audit_logs \
                     ORDER BY id DESC LIMIT ? OFFSET ?",
                )
                .bind(limit)
                .bind(offset)
                .fetch_all(self.pools.read())
                .await?;
                (total, rows)
            }
        };
        let total = u64::try_from(total)
            .map_err(|_| StorageError::InvalidData("negative mcp audit count".to_owned()))?;
        Ok((rows, total))
    }

    /// 当前审计日志行数。
    pub async fn count(&self) -> Result<u64, StorageError> {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mcp_audit_logs")
            .fetch_one(self.pools.read())
            .await?;
        u64::try_from(total)
            .map_err(|_| StorageError::InvalidData("negative mcp audit count".to_owned()))
    }

    /// 返回当前配置的保留行数上限。
    #[must_use]
    pub const fn max_rows(&self) -> usize {
        self.auth_max_rows.saturating_add(self.anon_max_rows)
    }
}

#[cfg(test)]
mod tests {
    use super::{MCP_AUDIT_MAX_ROWS, McpApiKeyRepo, McpAuditRepo, NewMcpApiKey, NewMcpAuditLog};
    use crate::database::Database;
    use crate::test_support::{TempDir, temp_dir};

    async fn database(label: &str) -> (Database, TempDir) {
        let dir = temp_dir(label);
        let db = Database::init(
            &format!("sqlite://{}", dir.path().join("omnipilot.db").display()),
            1,
        )
        .await
        .expect("database");
        (db, dir)
    }

    #[tokio::test]
    async fn mcp_key_round_trip_and_owner_delete() {
        let (db, _dir) = database("mcp-keys").await;
        sqlx::query("INSERT INTO users (name, is_active, is_superuser) VALUES ('agent', 1, 0)")
            .execute(db.pool())
            .await
            .expect("user");
        let repo = McpApiKeyRepo::new(db.pool().clone());
        let created = repo
            .create(&NewMcpApiKey {
                user_id: 1,
                name: "agent".to_owned(),
                key_prefix: "omcp_abc".to_owned(),
                key_hash: "a".repeat(64),
                scopes: vec!["media:read".to_owned()],
                expires_at: None,
            })
            .await
            .expect("create");
        assert_eq!(created.scopes, vec!["media:read".to_owned()]);
        let found = repo
            .find_by_hash(&"a".repeat(64))
            .await
            .expect("find")
            .expect("present");
        assert_eq!(found.id, created.id);
        assert!(
            !repo
                .delete_owned(created.id, Some(999))
                .await
                .expect("delete")
        );
        assert!(
            repo.delete_owned(created.id, Some(1))
                .await
                .expect("delete")
        );
        db.close().await;
    }

    #[tokio::test]
    async fn audit_insert_trims_to_limit_and_paginates() {
        let (db, _dir) = database("mcp-audit").await;
        sqlx::query("INSERT INTO users (name, is_active, is_superuser) VALUES ('agent', 1, 0)")
            .execute(db.pool())
            .await
            .expect("user");
        let repo = McpAuditRepo::with_limits(db.pool().clone(), 3, 1);
        for index in 0..5_i64 {
            repo.insert(&NewMcpAuditLog {
                key_id: None,
                user_id: Some(1),
                method: format!("method-{index}"),
                tool_name: Some("ping".to_owned()),
                status: "ok".to_owned(),
                error_code: None,
                duration_ms: index,
                authenticated: true,
            })
            .await
            .expect("insert");
        }
        assert_eq!(repo.count().await.expect("count"), 3);
        let (rows, total) = repo.list_page(Some(1), 1, 2).await.expect("page");
        assert_eq!(total, 3);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].method, "method-4");
        assert_eq!(rows[1].method, "method-3");
        assert_eq!(MCP_AUDIT_MAX_ROWS, 5000);
        db.close().await;
    }

    #[tokio::test]
    async fn audit_quotas_are_isolated_and_anonymous_never_evicts_authenticated() {
        let (db, _dir) = database("mcp-audit-quota").await;
        sqlx::query("INSERT INTO users (name, is_active, is_superuser) VALUES ('agent', 1, 0)")
            .execute(db.pool())
            .await
            .expect("user");
        let repo = McpAuditRepo::with_limits(db.pool().clone(), 2, 1);
        for index in 0..4_i64 {
            repo.insert(&NewMcpAuditLog {
                key_id: None,
                user_id: Some(1),
                method: format!("auth-{index}"),
                tool_name: None,
                status: "ok".to_owned(),
                error_code: None,
                duration_ms: 0,
                authenticated: true,
            })
            .await
            .expect("auth insert");
            repo.insert(&NewMcpAuditLog {
                key_id: None,
                user_id: None,
                method: format!("anon-{index}"),
                tool_name: None,
                status: "denied".to_owned(),
                error_code: Some("unauthorized".to_owned()),
                duration_ms: 0,
                authenticated: false,
            })
            .await
            .expect("anon insert");
        }
        let auth_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mcp_audit_logs WHERE authenticated = 1")
                .fetch_one(db.pool())
                .await
                .expect("auth count");
        let anon_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mcp_audit_logs WHERE authenticated = 0")
                .fetch_one(db.pool())
                .await
                .expect("anon count");
        assert_eq!(auth_count, 2);
        assert_eq!(anon_count, 1);
        assert_eq!(repo.count().await.expect("count"), 3);
        let (auth_rows, _) = repo.list_page(Some(1), 1, 10).await.expect("auth page");
        assert_eq!(auth_rows.len(), 2);
        assert!(auth_rows.iter().all(|row| row.authenticated));
        assert!(auth_rows.iter().all(|row| row.method.starts_with("auth-")));
        db.close().await;
    }

    #[tokio::test]
    async fn audit_sanitizes_method_and_degrades_stale_key_foreign_key() {
        let (db, _dir) = database("mcp-audit-fk").await;
        sqlx::query("INSERT INTO users (name, is_active, is_superuser) VALUES ('agent', 1, 0)")
            .execute(db.pool())
            .await
            .expect("user");
        let repo = McpAuditRepo::new(db.pool().clone());
        let recorded = repo
            .insert(&NewMcpAuditLog {
                key_id: Some(999_999),
                user_id: Some(1),
                method: "bad\u{0}\nmethod".to_owned(),
                tool_name: Some("ping".to_owned()),
                status: "denied".to_owned(),
                error_code: Some("unauthorized".to_owned()),
                duration_ms: 1,
                authenticated: true,
            })
            .await
            .expect("stale key audit must degrade instead of failing");
        assert_eq!(recorded.key_id, None);
        assert_eq!(recorded.method, "badmethod");
        let blank = repo
            .insert(&NewMcpAuditLog {
                key_id: None,
                user_id: None,
                method: "\u{0}\n".to_owned(),
                tool_name: None,
                status: "denied".to_owned(),
                error_code: None,
                duration_ms: 0,
                authenticated: false,
            })
            .await
            .expect("blank method fallback");
        assert_eq!(blank.method, "unknown");
        assert!(!blank.authenticated);
        db.close().await;
    }

    #[tokio::test]
    async fn audit_degrades_stale_user_foreign_key_even_with_stale_key() {
        let (db, _dir) = database("mcp-audit-user-fk").await;
        sqlx::query("INSERT INTO users (name, is_active, is_superuser) VALUES ('agent', 1, 0)")
            .execute(db.pool())
            .await
            .expect("user");
        let repo = McpAuditRepo::new(db.pool().clone());
        let recorded = repo
            .insert(&NewMcpAuditLog {
                key_id: Some(999_999),
                user_id: Some(888_888),
                method: "denied".to_owned(),
                tool_name: Some("ping".to_owned()),
                status: "denied".to_owned(),
                error_code: Some("unauthorized".to_owned()),
                duration_ms: 1,
                authenticated: true,
            })
            .await
            .expect("stale key and user audit must still persist");
        assert_eq!(recorded.key_id, None);
        assert_eq!(recorded.user_id, None);
        assert_eq!(repo.count().await.expect("count"), 1);
        db.close().await;
    }

    #[tokio::test]
    async fn mcp_key_cap_per_user_is_enforced() {
        let (db, _dir) = database("mcp-key-cap").await;
        sqlx::query("INSERT INTO users (name, is_active, is_superuser) VALUES ('agent', 1, 0)")
            .execute(db.pool())
            .await
            .expect("user");
        let repo = McpApiKeyRepo::new(db.pool().clone());
        for index in 0..64 {
            repo.create(&NewMcpApiKey {
                user_id: 1,
                name: format!("key-{index}"),
                key_prefix: "omcp_abc".to_owned(),
                key_hash: format!("{index:064x}"),
                scopes: vec!["media:read".to_owned()],
                expires_at: None,
            })
            .await
            .expect("within cap");
        }
        let error = repo
            .create(&NewMcpApiKey {
                user_id: 1,
                name: "overflow".to_owned(),
                key_prefix: "omcp_abc".to_owned(),
                key_hash: "f".repeat(64),
                scopes: vec!["media:read".to_owned()],
                expires_at: None,
            })
            .await
            .expect_err("cap enforced");
        assert!(matches!(error, crate::StorageError::Conflict(_)));
        db.close().await;
    }
}
