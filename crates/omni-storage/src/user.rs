use std::fmt;

use serde::Serialize;
use serde_json::Value;
use sqlx::Row as _;
use sqlx::sqlite::{SqlitePool, SqliteRow};

use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const USER_COLUMNS: &str = "id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings";
const SELECT_USER_BY_ID: &str = "SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings FROM users WHERE id = ?";
const SELECT_USER_BY_NAME: &str = "SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings FROM users WHERE name = ?";
const SELECT_ACTIVE_SUPERUSER: &str = "SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings FROM users WHERE is_active = 1 AND is_superuser = 1 ORDER BY id LIMIT 1";
const INSERT_USER: &str = "INSERT INTO users (name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings) VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?)";
const LOCK_SUPERUSERS: &str = "UPDATE users SET is_superuser = is_superuser WHERE is_superuser = 1";
const COUNT_ACTIVE_SUPERUSERS: &str =
    "SELECT COUNT(*) FROM users WHERE is_active = 1 AND is_superuser = 1";

/// 对外公开的用户记录。
///
/// 序列化时自动省略 `hashed_password` 与 `otp_secret`，避免凭据经 API 泄漏。
#[derive(Clone, PartialEq, Serialize)]
pub struct User {
    /// 数据库自增主键。
    pub id: i64,
    /// 唯一用户名。
    pub name: String,
    /// 邮箱，可空。
    pub email: Option<String>,
    /// 密码哈希，仅内部使用，不参与序列化。
    #[serde(skip_serializing)]
    pub hashed_password: Option<String>,
    /// 是否激活。
    pub is_active: bool,
    /// 是否超级管理员。
    pub is_superuser: bool,
    /// 头像地址或数据，可空。
    pub avatar: Option<String>,
    /// 是否启用 OTP。
    pub is_otp: bool,
    /// OTP 密钥明文（仅内存），仅内部使用，不参与序列化。
    #[serde(skip_serializing)]
    pub otp_secret: Option<String>,
    /// 权限 JSON。
    pub permissions: Value,
    /// 个性化设置 JSON。
    pub settings: Value,
}

/// 创建用户所需的字段集合。
#[derive(Clone)]
pub struct NewUser {
    /// 唯一用户名。
    pub name: String,
    /// 邮箱，可空。
    pub email: Option<String>,
    /// 已哈希密码，可空。
    pub hashed_password: Option<String>,
    /// 是否激活。
    pub is_active: bool,
    /// 是否超级管理员。
    pub is_superuser: bool,
    /// 头像，可空。
    pub avatar: Option<String>,
    /// 是否启用 OTP。
    pub is_otp: bool,
    /// OTP 密钥，可空。
    pub otp_secret: Option<String>,
    /// 权限 JSON。
    pub permissions: Value,
    /// 个性化设置 JSON。
    pub settings: Value,
}

impl fmt::Debug for NewUser {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewUser")
            .field("name", &self.name)
            .field("email", &self.email)
            .field("hashed_password", &"[REDACTED]")
            .field("is_active", &self.is_active)
            .field("is_superuser", &self.is_superuser)
            .field("avatar", &self.avatar)
            .field("is_otp", &self.is_otp)
            .field("otp_secret", &"[REDACTED]")
            .field("permissions", &self.permissions)
            .field("settings", &self.settings)
            .finish()
    }
}

impl fmt::Debug for User {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("User")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("email", &self.email)
            .field("hashed_password", &"[REDACTED]")
            .field("is_active", &self.is_active)
            .field("is_superuser", &self.is_superuser)
            .field("avatar", &self.avatar)
            .field("is_otp", &self.is_otp)
            .field("otp_secret", &"[REDACTED]")
            .field("permissions", &self.permissions)
            .field("settings", &self.settings)
            .finish()
    }
}

/// 用户部分更新补丁；`None` 表示省略该字段，保持数据库中的当前值。
///
/// `email` 与 `avatar` 使用双 `Option`：`None` 省略，`Some(None)` 显式清空，
/// `Some(Some(value))` 写入新值。
#[derive(Clone, Default, PartialEq)]
pub struct UserPatch {
    /// 新用户名。
    pub name: Option<String>,
    /// 新邮箱或显式清空。
    pub email: Option<Option<String>>,
    /// 新密码哈希；仅显式提供时更新。
    pub hashed_password: Option<String>,
    /// 新激活状态。
    pub is_active: Option<bool>,
    /// 新超级管理员标记。
    pub is_superuser: Option<bool>,
    /// 新头像或显式清空。
    pub avatar: Option<Option<String>>,
    /// 新 OTP 启用标记。
    pub is_otp: Option<bool>,
    /// 新 OTP 密钥；普通资料更新不会触碰。
    pub otp_secret: Option<String>,
    /// 新权限 JSON。
    pub permissions: Option<Value>,
    /// 新个性化设置 JSON。
    pub settings: Option<Value>,
}

impl fmt::Debug for UserPatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UserPatch")
            .field("name", &self.name)
            .field("email", &self.email)
            .field("hashed_password", &"[REDACTED]")
            .field("is_active", &self.is_active)
            .field("is_superuser", &self.is_superuser)
            .field("avatar", &self.avatar)
            .field("is_otp", &self.is_otp)
            .field("otp_secret", &"[REDACTED]")
            .field("permissions", &self.permissions)
            .field("settings", &self.settings)
            .finish()
    }
}

/// 用户列表查询结果，包含当前窗口条目与精确总数。
#[derive(Debug, Clone, PartialEq)]
pub struct UserList {
    /// 当前页用户。
    pub users: Vec<User>,
    /// 用户总数。
    pub total: u64,
}

/// 首次初始化结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitializationOutcome {
    /// 已完成初始化。
    Initialized,
    /// 系统已有用户，未做任何修改。
    AlreadyInitialized,
}

/// 用户仓储，对应 `users` 表；`otp_secret` 由 [`CredentialVault`] 透明加密。
#[derive(Debug, Clone)]
pub struct UserRepo {
    pool: SqlitePool,
    vault: CredentialVault,
}

impl UserRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool, vault: CredentialVault) -> Self {
        Self { pool, vault }
    }

    /// 查询用户列表与总数。
    ///
    /// `page` 与 `page_size` 同时为 `None` 时返回全量；任一提供时启用 1-based
    /// 分页，缺省页码为 `1`、每页 `20`。
    pub async fn list(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<UserList, StorageError> {
        let mut transaction = self.pool.begin().await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&mut *transaction)
            .await?;
        let total = u64::try_from(total)
            .map_err(|_| StorageError::InvalidData("negative user count".to_owned()))?;
        let rows = if page.is_none() && page_size.is_none() {
            let sql = format!("SELECT {USER_COLUMNS} FROM users ORDER BY id");
            sqlx::query(&sql).fetch_all(&mut *transaction).await?
        } else {
            let page = u64::from(page.unwrap_or(1).max(1));
            let page_size = u64::from(page_size.unwrap_or(20).max(1));
            let offset = (page - 1).saturating_mul(page_size);
            let limit = i64::try_from(page_size).map_err(|_| {
                StorageError::InvalidData("page size exceeds SQLite integer range".to_owned())
            })?;
            let offset = i64::try_from(offset).map_err(|_| {
                StorageError::InvalidData(
                    "pagination offset exceeds SQLite integer range".to_owned(),
                )
            })?;
            let sql = format!("SELECT {USER_COLUMNS} FROM users ORDER BY id LIMIT ? OFFSET ?");
            sqlx::query(&sql)
                .bind(limit)
                .bind(offset)
                .fetch_all(&mut *transaction)
                .await?
        };
        transaction.commit().await?;
        let users = rows
            .iter()
            .map(|row| user_from_row(row, &self.vault))
            .collect::<Result<Vec<User>, StorageError>>()?;
        Ok(UserList { users, total })
    }

    /// 返回用户精确总数。
    pub async fn count(&self) -> Result<u64, StorageError> {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?;
        u64::try_from(total)
            .map_err(|_| StorageError::InvalidData("negative user count".to_owned()))
    }

    /// 按主键查询用户。
    pub async fn get_by_id(&self, user_id: i64) -> Result<Option<User>, StorageError> {
        let row = sqlx::query(SELECT_USER_BY_ID)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref()
            .map(|row| user_from_row(row, &self.vault))
            .transpose()
    }

    /// 按用户名查询用户。
    pub async fn get_by_name(&self, name: &str) -> Result<Option<User>, StorageError> {
        let row = sqlx::query(SELECT_USER_BY_NAME)
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref()
            .map(|row| user_from_row(row, &self.vault))
            .transpose()
    }

    /// 返回主键最小的启用超级管理员，用于 API Key 身份映射。
    pub async fn get_active_superuser(&self) -> Result<Option<User>, StorageError> {
        let row = sqlx::query(SELECT_ACTIVE_SUPERUSER)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref()
            .map(|row| user_from_row(row, &self.vault))
            .transpose()
    }

    /// 统计启用状态的超级管理员数量。
    pub async fn count_active_superusers(&self) -> Result<u64, StorageError> {
        let total: i64 = sqlx::query_scalar(COUNT_ACTIVE_SUPERUSERS)
            .fetch_one(&self.pool)
            .await?;
        u64::try_from(total)
            .map_err(|_| StorageError::InvalidData("negative superuser count".to_owned()))
    }

    /// 判断系统中是否已经存在任意用户。
    pub async fn has_users(&self) -> Result<bool, StorageError> {
        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users)")
            .fetch_one(&self.pool)
            .await?;
        Ok(exists != 0)
    }

    /// 创建用户；用户名重复时返回 [`StorageError::UserNameConflict`]。
    pub async fn create(&self, new_user: &NewUser) -> Result<User, StorageError> {
        let permissions = encode_json(&new_user.permissions, "permissions")?;
        let settings = encode_json(&new_user.settings, "settings")?;
        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(INSERT_USER)
            .bind(&new_user.name)
            .bind(&new_user.email)
            .bind(&new_user.hashed_password)
            .bind(new_user.is_active)
            .bind(new_user.is_superuser)
            .bind(&new_user.avatar)
            .bind(new_user.is_otp)
            .bind(permissions)
            .bind(settings)
            .execute(&mut *transaction)
            .await
            .map_err(|error| map_user_write_error(error, &new_user.name))?;
        let row_id = result.last_insert_rowid();
        if let Some(secret) = &new_user.otp_secret {
            let encrypted = self
                .vault
                .encrypt_field("users", "otp_secret", row_id, secret)?;
            sqlx::query("UPDATE users SET otp_secret = ? WHERE id = ?")
                .bind(encrypted)
                .bind(row_id)
                .execute(&mut *transaction)
                .await?;
        }
        let row = sqlx::query(SELECT_USER_BY_ID)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let user = user_from_row(&row, &self.vault)?;
        transaction.commit().await?;
        Ok(user)
    }

    /// 原子地部分更新用户字段。
    pub async fn update(&self, user_id: i64, patch: &UserPatch) -> Result<User, StorageError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(LOCK_SUPERUSERS)
            .execute(&mut *transaction)
            .await?;

        let existing_row = sqlx::query(SELECT_USER_BY_ID)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(existing_row) = existing_row else {
            transaction.rollback().await?;
            return Err(StorageError::UserNotFound(user_id));
        };
        let existing = user_from_row(&existing_row, &self.vault)?;
        let mut merged = existing.clone();
        if let Some(name) = &patch.name {
            merged.name = name.clone();
        }
        if let Some(email) = &patch.email {
            merged.email = email.clone();
        }
        if let Some(hashed_password) = &patch.hashed_password {
            merged.hashed_password = Some(hashed_password.clone());
        }
        if let Some(is_active) = patch.is_active {
            merged.is_active = is_active;
        }
        if let Some(is_superuser) = patch.is_superuser {
            merged.is_superuser = is_superuser;
        }
        if let Some(avatar) = &patch.avatar {
            merged.avatar = avatar.clone();
        }
        if let Some(is_otp) = patch.is_otp {
            merged.is_otp = is_otp;
        }
        if let Some(otp_secret) = &patch.otp_secret {
            merged.otp_secret = Some(otp_secret.clone());
        }
        if let Some(permissions) = &patch.permissions {
            merged.permissions = permissions.clone();
        }
        if let Some(settings) = &patch.settings {
            merged.settings = settings.clone();
        }

        let removes_active_superuser = existing.is_active
            && existing.is_superuser
            && !(merged.is_active && merged.is_superuser);
        if removes_active_superuser {
            let administrators: i64 = sqlx::query_scalar(COUNT_ACTIVE_SUPERUSERS)
                .fetch_one(&mut *transaction)
                .await?;
            if administrators <= 1 {
                transaction.rollback().await?;
                return Err(StorageError::LastActiveSuperuser);
            }
        }

        let permissions = encode_json(&merged.permissions, "permissions")?;
        let settings = encode_json(&merged.settings, "settings")?;
        let encrypted_otp = match &merged.otp_secret {
            Some(secret) => {
                Some(
                    self.vault
                        .encrypt_field("users", "otp_secret", user_id, secret)?,
                )
            }
            None => None,
        };
        let update_result = sqlx::query(
            "UPDATE users SET name = ?, email = ?, hashed_password = ?, is_active = ?, \
             is_superuser = ?, avatar = ?, is_otp = ?, otp_secret = ?, permissions = ?, settings = ? \
             WHERE id = ?",
        )
        .bind(&merged.name)
        .bind(&merged.email)
        .bind(&merged.hashed_password)
        .bind(merged.is_active)
        .bind(merged.is_superuser)
        .bind(&merged.avatar)
        .bind(merged.is_otp)
        .bind(encrypted_otp)
        .bind(permissions)
        .bind(settings)
        .bind(user_id)
        .execute(&mut *transaction)
        .await;
        if let Err(error) = update_result {
            let _ = transaction.rollback().await;
            return Err(map_user_write_error(error, &merged.name));
        }
        let updated_row = sqlx::query(SELECT_USER_BY_ID)
            .bind(user_id)
            .fetch_one(&mut *transaction)
            .await?;
        let updated = user_from_row(&updated_row, &self.vault)?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 原子删除用户；删除最后一个启用的超级管理员会被拒绝。
    pub async fn delete(&self, user_id: i64) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(LOCK_SUPERUSERS)
            .execute(&mut *transaction)
            .await?;

        let existing_row = sqlx::query(SELECT_USER_BY_ID)
            .bind(user_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(existing_row) = existing_row else {
            transaction.rollback().await?;
            return Ok(false);
        };
        let existing = user_from_row(&existing_row, &self.vault)?;

        if existing.is_active && existing.is_superuser {
            let administrators: i64 = sqlx::query_scalar(COUNT_ACTIVE_SUPERUSERS)
                .fetch_one(&mut *transaction)
                .await?;
            if administrators <= 1 {
                transaction.rollback().await?;
                return Err(StorageError::LastActiveSuperuser);
            }
        }

        let result = sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 原子完成首次初始化：加密写入 `auth.api_token` 并创建首个激活超级管理员。
    pub async fn initialize(
        &self,
        new_user: &NewUser,
        api_key: &str,
    ) -> Result<InitializationOutcome, StorageError> {
        let permissions = encode_json(&new_user.permissions, "permissions")?;
        let settings = encode_json(&new_user.settings, "settings")?;
        let api_token_json =
            serde_json::to_string(&Value::String(api_key.to_owned())).map_err(|error| {
                StorageError::InvalidData(format!("invalid API token JSON: {error}"))
            })?;
        let encrypted_api_token = self.vault.encrypt_field(
            "system_settings",
            "value",
            "auth.api_token",
            &api_token_json,
        )?;

        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO system_settings (key, value) VALUES ('auth.api_token', ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(encrypted_api_token)
        .execute(&mut *transaction)
        .await?;

        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users)")
            .fetch_one(&mut *transaction)
            .await?;
        if exists != 0 {
            transaction.rollback().await?;
            return Ok(InitializationOutcome::AlreadyInitialized);
        }

        let insert_result = sqlx::query(INSERT_USER)
            .bind(&new_user.name)
            .bind(&new_user.email)
            .bind(&new_user.hashed_password)
            .bind(new_user.is_active)
            .bind(new_user.is_superuser)
            .bind(&new_user.avatar)
            .bind(new_user.is_otp)
            .bind(permissions)
            .bind(settings)
            .execute(&mut *transaction)
            .await;
        let row_id = match insert_result {
            Ok(result) => result.last_insert_rowid(),
            Err(error) => {
                let _ = transaction.rollback().await;
                return Err(map_user_write_error(error, &new_user.name));
            }
        };
        if let Some(secret) = &new_user.otp_secret {
            let encrypted = self
                .vault
                .encrypt_field("users", "otp_secret", row_id, secret)?;
            sqlx::query("UPDATE users SET otp_secret = ? WHERE id = ?")
                .bind(encrypted)
                .bind(row_id)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(InitializationOutcome::Initialized)
    }
}

fn user_from_row(row: &SqliteRow, vault: &CredentialVault) -> Result<User, StorageError> {
    let id: i64 = row.try_get("id")?;
    let permissions_raw: String = row.try_get("permissions")?;
    let settings_raw: String = row.try_get("settings")?;
    let permissions = serde_json::from_str(&permissions_raw)
        .map_err(|error| StorageError::InvalidData(format!("invalid permissions JSON: {error}")))?;
    let settings = serde_json::from_str(&settings_raw)
        .map_err(|error| StorageError::InvalidData(format!("invalid settings JSON: {error}")))?;
    let otp_raw: Option<String> = row.try_get("otp_secret")?;
    let otp_secret = match otp_raw {
        Some(raw) if raw.starts_with(CIPHERTEXT_PREFIX) => {
            Some(vault.decrypt_field("users", "otp_secret", id, &raw)?)
        }
        Some(_) => {
            return Err(StorageError::Encryption(format!(
                "users.otp_secret for row {id} is not encrypted"
            )));
        }
        None => None,
    };
    Ok(User {
        id,
        name: row.try_get("name")?,
        email: row.try_get("email")?,
        hashed_password: row.try_get("hashed_password")?,
        is_active: row.try_get("is_active")?,
        is_superuser: row.try_get("is_superuser")?,
        avatar: row.try_get("avatar")?,
        is_otp: row.try_get("is_otp")?,
        otp_secret,
        permissions,
        settings,
    })
}

fn encode_json(value: &Value, field: &str) -> Result<String, StorageError> {
    serde_json::to_string(value)
        .map_err(|error| StorageError::InvalidData(format!("invalid {field} JSON: {error}")))
}

fn map_user_write_error(error: sqlx::Error, name: &str) -> StorageError {
    if let sqlx::Error::Database(database_error) = &error {
        if database_error.is_unique_violation() {
            return StorageError::UserNameConflict(name.to_owned());
        }
    }
    StorageError::Database(error)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{InitializationOutcome, NewUser, UserPatch, UserRepo};
    use crate::database::Database;
    use crate::error::StorageError;
    use crate::system_settings::SystemSettingsRepo;
    use crate::test_support::{temp_dir, test_database};
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    fn new_user(name: &str, is_superuser: bool, is_active: bool) -> NewUser {
        NewUser {
            name: name.to_owned(),
            email: Some(format!("{name}@example.com")),
            hashed_password: Some("$argon2id$test-hash".to_owned()),
            is_active,
            is_superuser,
            avatar: None,
            is_otp: false,
            otp_secret: Some("otp-secret-value".to_owned()),
            permissions: json!({"search": true}),
            settings: json!({"theme": "dark"}),
        }
    }

    fn repo_for(database: &Database, vault: CredentialVault) -> UserRepo {
        UserRepo::new(database.pool().clone(), vault)
    }

    #[tokio::test]
    async fn create_get_and_serialize_never_leaks_credentials() {
        let (database, _dir) = test_database("user-create").await;
        let vault = CredentialVault::generate().expect("vault");
        let repo = repo_for(&database, vault.clone());
        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user is created");
        assert_eq!(created.name, "alice");
        assert_eq!(created.otp_secret.as_deref(), Some("otp-secret-value"));
        let encoded = serde_json::to_value(&created).expect("user serializes");
        assert!(encoded.get("hashed_password").is_none());
        assert!(encoded.get("otp_secret").is_none());
        let raw: String = sqlx::query_scalar("SELECT otp_secret FROM users WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("raw otp");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("otp-secret-value"));
        assert_eq!(
            repo.get_by_name("alice")
                .await
                .expect("lookup works")
                .expect("user exists")
                .id,
            created.id
        );
        assert!(matches!(
            repo.create(&new_user("alice", false, true)).await,
            Err(StorageError::UserNameConflict(_))
        ));
        assert!(format!("{created:?}").contains("[REDACTED]"));
        let _ = vault;
        database.close().await;
    }

    #[tokio::test]
    async fn list_supports_1_based_pagination_with_total_and_default_size() {
        let (database, _dir) = test_database("user-list").await;
        let repo = repo_for(&database, CredentialVault::generate().expect("vault"));
        for index in 0..25 {
            repo.create(&new_user(&format!("user-{index:02}"), false, true))
                .await
                .expect("user is created");
        }
        let default_page = repo.list(Some(1), None).await.expect("page works");
        assert_eq!(default_page.total, 25);
        assert_eq!(default_page.users.len(), 20);
        let second_page = repo.list(Some(2), Some(20)).await.expect("page works");
        assert_eq!(second_page.users.len(), 5);
        assert_eq!(second_page.users[0].name, "user-20");
        assert!(
            repo.list(Some(4), Some(20))
                .await
                .expect("page works")
                .users
                .is_empty()
        );
        database.close().await;
    }

    #[tokio::test]
    async fn update_guards_last_active_superuser_and_encrypts_otp_secret() {
        let (database, _dir) = test_database("user-update").await;
        let vault = CredentialVault::generate().expect("vault");
        let repo = repo_for(&database, vault);
        let admin = repo
            .create(&new_user("admin", true, true))
            .await
            .expect("admin");
        let demoted = UserPatch {
            is_superuser: Some(false),
            ..UserPatch::default()
        };
        assert!(matches!(
            repo.update(admin.id, &demoted).await,
            Err(StorageError::LastActiveSuperuser)
        ));
        let updated = UserPatch {
            name: Some("renamed-admin".to_owned()),
            email: Some(None),
            otp_secret: Some("new-otp-secret".to_owned()),
            ..UserPatch::default()
        };
        let saved = repo
            .update(admin.id, &updated)
            .await
            .expect("update succeeds");
        assert_eq!(saved.name, "renamed-admin");
        assert_eq!(saved.email, None);
        assert_eq!(saved.otp_secret.as_deref(), Some("new-otp-secret"));
        let raw: String = sqlx::query_scalar("SELECT otp_secret FROM users WHERE id = ?")
            .bind(admin.id)
            .fetch_one(database.pool())
            .await
            .expect("raw otp");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("new-otp-secret"));
        database.close().await;
    }

    #[tokio::test]
    async fn delete_guards_last_active_superuser_and_reports_missing() {
        let (database, _dir) = test_database("user-delete").await;
        let repo = repo_for(&database, CredentialVault::generate().expect("vault"));
        let admin = repo
            .create(&new_user("admin", true, true))
            .await
            .expect("admin");
        assert!(matches!(
            repo.delete(admin.id).await,
            Err(StorageError::LastActiveSuperuser)
        ));
        let second = repo
            .create(&new_user("second", true, true))
            .await
            .expect("second");
        assert!(repo.delete(second.id).await.expect("delete works"));
        assert!(!repo.delete(second.id).await.expect("delete works"));
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_deletes_preserve_one_active_superuser() {
        let dir = temp_dir("user-concurrent-delete");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        let repo = repo_for(&database, CredentialVault::generate().expect("vault"));
        let first = repo
            .create(&new_user("admin-one", true, true))
            .await
            .expect("first");
        let second = repo
            .create(&new_user("admin-two", true, true))
            .await
            .expect("second");
        let first_repo = repo.clone();
        let second_repo = repo.clone();
        let (first_result, second_result) =
            tokio::join!(first_repo.delete(first.id), second_repo.delete(second.id));
        let outcomes = [first_result, second_result];
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| matches!(result, Ok(true)))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|result| matches!(result, Err(StorageError::LastActiveSuperuser)))
                .count(),
            1
        );
        database.close().await;
    }

    #[tokio::test]
    async fn initialize_is_atomic_and_encrypts_api_token() {
        let (database, _dir) = test_database("user-initialize").await;
        let vault = CredentialVault::generate().expect("vault");
        let repo = repo_for(&database, vault.clone());
        let settings = SystemSettingsRepo::new(database.pool().clone(), vault);
        let admin = new_user("admin", true, true);
        assert_eq!(
            repo.initialize(&admin, "init-api-token-value")
                .await
                .expect("first initialization succeeds"),
            InitializationOutcome::Initialized
        );
        assert!(repo.has_users().await.expect("has_users works"));
        assert_eq!(
            settings.get("auth.api_token").await.expect("setting"),
            Some(json!("init-api-token-value"))
        );
        let raw: String =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'auth.api_token'")
                .fetch_one(database.pool())
                .await
                .expect("raw token");
        assert!(raw.starts_with(CIPHERTEXT_PREFIX));
        assert!(!raw.contains("init-api-token-value"));
        assert_eq!(
            repo.initialize(
                &new_user("other-admin", true, true),
                "another-api-key-value"
            )
            .await
            .expect("second initialization is rejected"),
            InitializationOutcome::AlreadyInitialized
        );
        assert_eq!(repo.count().await.expect("count"), 1);
        assert_eq!(
            settings.get("auth.api_token").await.expect("setting"),
            Some(json!("init-api-token-value"))
        );
        database.close().await;
    }

    #[tokio::test]
    async fn partial_update_preserves_omitted_fields_and_clears_explicit_nulls() {
        let (database, _dir) = test_database("user-patch").await;
        let repo = repo_for(&database, CredentialVault::generate().expect("vault"));
        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user");
        let updated = repo
            .update(
                created.id,
                &UserPatch {
                    name: Some("renamed".to_owned()),
                    settings: Some(json!({"theme": "light"})),
                    ..UserPatch::default()
                },
            )
            .await
            .expect("partial update succeeds");
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.email, created.email);
        assert_eq!(updated.otp_secret, created.otp_secret);
        assert_eq!(updated.settings, json!({"theme": "light"}));
        let cleared = repo
            .update(
                created.id,
                &UserPatch {
                    email: Some(None),
                    avatar: Some(None),
                    ..UserPatch::default()
                },
            )
            .await
            .expect("explicit clear succeeds");
        assert_eq!(cleared.email, None);
        assert_eq!(cleared.avatar, None);
        assert!(matches!(
            repo.update(9_999, &UserPatch::default()).await,
            Err(StorageError::UserNotFound(9_999))
        ));
        database.close().await;
    }

    #[tokio::test]
    async fn legacy_plaintext_otp_is_rejected_until_backfilled() {
        let (database, _dir) = test_database("user-legacy-otp").await;
        let vault = CredentialVault::generate().expect("vault");
        let repo = repo_for(&database, vault.clone());
        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user");
        sqlx::query("UPDATE users SET otp_secret = 'legacy-plaintext-otp' WHERE id = ?")
            .bind(created.id)
            .execute(database.pool())
            .await
            .expect("tamper");
        assert!(matches!(
            repo.get_by_id(created.id).await,
            Err(StorageError::Encryption(_))
        ));
        database
            .migrate_credentials(&vault)
            .await
            .expect("backfill works");
        let loaded = repo
            .get_by_id(created.id)
            .await
            .expect("read")
            .expect("user");
        assert_eq!(loaded.otp_secret.as_deref(), Some("legacy-plaintext-otp"));
        database.close().await;
    }
}
