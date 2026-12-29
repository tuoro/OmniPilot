use std::fmt;

use serde::Serialize;
use serde_json::Value;
use sqlx::Row as _;
use sqlx::sqlite::{SqlitePool, SqliteRow};

use crate::error::StorageError;

const USER_COLUMNS: &str = "id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings";
const SELECT_USER_BY_ID: &str = "SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings FROM \"user\" WHERE id = ?";
const SELECT_USER_BY_NAME: &str = "SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings FROM \"user\" WHERE name = ?";
const SELECT_ACTIVE_SUPERUSER: &str = "SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings FROM \"user\" WHERE is_active = 1 AND is_superuser = 1 ORDER BY id LIMIT 1";
const INSERT_USER: &str = "INSERT INTO \"user\" (name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret, permissions, settings) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
const UPDATE_USER: &str = "UPDATE \"user\" SET name = ?, email = ?, hashed_password = ?, is_active = ?, is_superuser = ?, avatar = ?, is_otp = ?, otp_secret = ?, permissions = ?, settings = ? WHERE id = ?";
const LOCK_SUPERUSERS: &str =
    "UPDATE \"user\" SET is_superuser = is_superuser WHERE is_superuser = 1";
const COUNT_ACTIVE_SUPERUSERS: &str =
    "SELECT COUNT(*) FROM \"user\" WHERE is_active = 1 AND is_superuser = 1";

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
    /// OTP 密钥，仅内部使用，不参与序列化。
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

/// 用户仓储，对应上游 `user` 表。
#[derive(Debug, Clone)]
pub struct UserRepo {
    pool: SqlitePool,
}

impl UserRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// 查询用户列表与总数。
    ///
    /// `page` 与 `page_size` 同时为 `None` 时返回全量；任一提供时启用分页，
    /// 缺省页码为 `1`、每页 `50`。
    pub async fn list(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<UserList, StorageError> {
        let mut transaction = self.pool.begin().await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM \"user\"")
            .fetch_one(&mut *transaction)
            .await?;
        let total = u64::try_from(total)
            .map_err(|_| StorageError::InvalidData("negative user count".to_owned()))?;
        let rows = if page.is_none() && page_size.is_none() {
            let sql = format!("SELECT {USER_COLUMNS} FROM \"user\" ORDER BY id");
            sqlx::query(&sql).fetch_all(&mut *transaction).await?
        } else {
            let page = u64::from(page.unwrap_or(1).max(1));
            let page_size = u64::from(page_size.unwrap_or(50).max(1));
            let offset = (page - 1).saturating_mul(page_size);
            let limit = i64::try_from(page_size).map_err(|_| {
                StorageError::InvalidData("page size exceeds SQLite integer range".to_owned())
            })?;
            let offset = i64::try_from(offset).map_err(|_| {
                StorageError::InvalidData(
                    "pagination offset exceeds SQLite integer range".to_owned(),
                )
            })?;
            let sql = format!("SELECT {USER_COLUMNS} FROM \"user\" ORDER BY id LIMIT ? OFFSET ?");
            sqlx::query(&sql)
                .bind(limit)
                .bind(offset)
                .fetch_all(&mut *transaction)
                .await?
        };
        transaction.commit().await?;
        let users = rows
            .iter()
            .map(user_from_row)
            .collect::<Result<Vec<User>, StorageError>>()?;
        Ok(UserList { users, total })
    }

    /// 返回用户精确总数。
    pub async fn count(&self) -> Result<u64, StorageError> {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM \"user\"")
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
        row.as_ref().map(user_from_row).transpose()
    }

    /// 按用户名查询用户。
    pub async fn get_by_name(&self, name: &str) -> Result<Option<User>, StorageError> {
        let row = sqlx::query(SELECT_USER_BY_NAME)
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(user_from_row).transpose()
    }

    /// 返回主键最小的启用超级管理员，用于 API Key 身份映射。
    pub async fn get_active_superuser(&self) -> Result<Option<User>, StorageError> {
        let row = sqlx::query(SELECT_ACTIVE_SUPERUSER)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(user_from_row).transpose()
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
        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM \"user\")")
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
            .bind(&new_user.otp_secret)
            .bind(permissions)
            .bind(settings)
            .execute(&mut *transaction)
            .await
            .map_err(|error| map_user_write_error(error, &new_user.name))?;
        let row = sqlx::query(SELECT_USER_BY_ID)
            .bind(result.last_insert_rowid())
            .fetch_one(&mut *transaction)
            .await?;
        let user = user_from_row(&row)?;
        transaction.commit().await?;
        Ok(user)
    }

    /// 原子地部分更新用户字段。
    ///
    /// 事务内先锁定超级管理员集合再重读当前行，并将补丁合并到最新值上；
    /// 省略的字段保持原值，`otp_secret` 仅在补丁显式提供时更新。
    /// 若更新会使最后一个启用的超级管理员失活或降权，返回
    /// [`StorageError::LastActiveSuperuser`] 并回滚。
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
        let existing = user_from_row(&existing_row)?;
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
        let update_result = sqlx::query(UPDATE_USER)
            .bind(&merged.name)
            .bind(&merged.email)
            .bind(&merged.hashed_password)
            .bind(merged.is_active)
            .bind(merged.is_superuser)
            .bind(&merged.avatar)
            .bind(merged.is_otp)
            .bind(&merged.otp_secret)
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
        let updated = user_from_row(&updated_row)?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 原子删除用户。
    ///
    /// 删除最后一个启用的超级管理员会返回 [`StorageError::LastActiveSuperuser`]；
    /// 用户不存在返回 `Ok(false)`。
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
        let existing = user_from_row(&existing_row)?;

        if existing.is_active && existing.is_superuser {
            let administrators: i64 = sqlx::query_scalar(COUNT_ACTIVE_SUPERUSERS)
                .fetch_one(&mut *transaction)
                .await?;
            if administrators <= 1 {
                transaction.rollback().await?;
                return Err(StorageError::LastActiveSuperuser);
            }
        }

        let result = sqlx::query("DELETE FROM \"user\" WHERE id = ?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 原子完成首次初始化：写入 API_TOKEN 并创建首个激活超级管理员。
    ///
    /// 先对 `systemconfig` 执行 upsert 以立即取得 SQLite 写锁，再检查用户表；
    /// 若已有用户则回滚并返回 [`InitializationOutcome::AlreadyInitialized`]，
    /// 从而在并发初始化请求下保证仅有一个成功。
    pub async fn initialize(
        &self,
        new_user: &NewUser,
        api_key: &str,
    ) -> Result<InitializationOutcome, StorageError> {
        let permissions = encode_json(&new_user.permissions, "permissions")?;
        let settings = encode_json(&new_user.settings, "settings")?;
        let api_token = encode_json(&Value::String(api_key.to_owned()), "API_TOKEN")?;

        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO systemconfig (key, value) VALUES ('API_TOKEN', ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(api_token)
        .execute(&mut *transaction)
        .await?;

        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM \"user\")")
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
            .bind(&new_user.otp_secret)
            .bind(permissions)
            .bind(settings)
            .execute(&mut *transaction)
            .await;
        if let Err(error) = insert_result {
            let _ = transaction.rollback().await;
            return Err(map_user_write_error(error, &new_user.name));
        }
        transaction.commit().await?;
        Ok(InitializationOutcome::Initialized)
    }
}

fn user_from_row(row: &SqliteRow) -> Result<User, StorageError> {
    let permissions_raw: String = row.try_get("permissions")?;
    let settings_raw: String = row.try_get("settings")?;
    let permissions = serde_json::from_str(&permissions_raw)
        .map_err(|error| StorageError::InvalidData(format!("invalid permissions JSON: {error}")))?;
    let settings = serde_json::from_str(&settings_raw)
        .map_err(|error| StorageError::InvalidData(format!("invalid settings JSON: {error}")))?;
    Ok(User {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        email: row.try_get("email")?,
        hashed_password: row.try_get("hashed_password")?,
        is_active: row.try_get("is_active")?,
        is_superuser: row.try_get("is_superuser")?,
        avatar: row.try_get("avatar")?,
        is_otp: row.try_get("is_otp")?,
        otp_secret: row.try_get("otp_secret")?,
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
    use crate::system_config::SystemConfigRepo;
    use crate::test_support::{temp_dir, test_database};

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

    #[tokio::test]
    async fn create_get_and_serialize_never_leaks_credentials() {
        let (database, _dir) = test_database("user-create").await;
        let repo = UserRepo::new(database.pool().clone());

        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user is created");
        assert_eq!(created.name, "alice");
        assert_eq!(created.email.as_deref(), Some("alice@example.com"));
        assert_eq!(created.permissions, json!({"search": true}));
        assert_eq!(created.settings, json!({"theme": "dark"}));
        assert_eq!(
            repo.get_by_id(created.id)
                .await
                .expect("lookup works")
                .expect("user exists")
                .name,
            "alice"
        );
        assert_eq!(
            repo.get_by_name("alice")
                .await
                .expect("lookup works")
                .expect("user exists")
                .id,
            created.id
        );

        let encoded = serde_json::to_value(&created).expect("user serializes");
        assert!(encoded.get("hashed_password").is_none());
        assert!(encoded.get("otp_secret").is_none());
        assert_eq!(encoded["name"], "alice");

        let duplicate = repo.create(&new_user("alice", false, true)).await;
        assert!(matches!(duplicate, Err(StorageError::UserNameConflict(_))));
        database.close().await;
    }

    #[tokio::test]
    async fn list_supports_full_and_paginated_queries_with_total() {
        let (database, _dir) = test_database("user-list").await;
        let repo = UserRepo::new(database.pool().clone());
        for index in 0..5 {
            repo.create(&new_user(&format!("user-{index}"), false, true))
                .await
                .expect("user is created");
        }

        let all = repo.list(None, None).await.expect("full list works");
        assert_eq!(all.total, 5);
        assert_eq!(all.users.len(), 5);
        assert_eq!(all.users[0].name, "user-0");

        let first_page = repo.list(Some(1), Some(2)).await.expect("page works");
        assert_eq!(first_page.total, 5);
        assert_eq!(first_page.users.len(), 2);
        assert_eq!(first_page.users[0].name, "user-0");

        let second_page = repo.list(Some(2), Some(2)).await.expect("page works");
        assert_eq!(second_page.users.len(), 2);
        assert_eq!(second_page.users[0].name, "user-2");

        let last_page = repo.list(Some(3), Some(2)).await.expect("page works");
        assert_eq!(last_page.users.len(), 1);
        assert_eq!(last_page.users[0].name, "user-4");

        let beyond = repo.list(Some(4), Some(2)).await.expect("page works");
        assert!(beyond.users.is_empty());
        assert_eq!(beyond.total, 5);

        let default_size = repo.list(Some(1), None).await.expect("default size works");
        assert_eq!(default_size.users.len(), 5);
        database.close().await;
    }

    #[tokio::test]
    async fn update_guards_last_active_superuser_and_updates_fields() {
        let (database, _dir) = test_database("user-update").await;
        let repo = UserRepo::new(database.pool().clone());
        let admin = repo
            .create(&new_user("admin", true, true))
            .await
            .expect("admin is created");
        assert_eq!(
            repo.count_active_superusers().await.expect("count works"),
            1
        );

        let demoted = UserPatch {
            is_superuser: Some(false),
            ..UserPatch::default()
        };
        let result = repo.update(admin.id, &demoted).await;
        assert!(matches!(result, Err(StorageError::LastActiveSuperuser)));
        let stored_admin = repo
            .get_by_id(admin.id)
            .await
            .expect("lookup works")
            .expect("admin exists");
        assert!(stored_admin.is_superuser);

        let updated = UserPatch {
            name: Some("renamed-admin".to_owned()),
            email: Some(None),
            permissions: Some(json!({"admin": true})),
            settings: Some(json!({})),
            ..UserPatch::default()
        };
        let saved = repo
            .update(admin.id, &updated)
            .await
            .expect("update succeeds");
        assert_eq!(saved.name, "renamed-admin");
        assert_eq!(saved.email, None);
        assert_eq!(saved.permissions, json!({"admin": true}));
        assert_eq!(
            repo.get_by_name("renamed-admin")
                .await
                .expect("lookup works")
                .expect("renamed admin exists")
                .id,
            admin.id
        );

        let second = repo
            .create(&new_user("second-admin", true, true))
            .await
            .expect("second admin is created");
        assert_eq!(
            repo.count_active_superusers().await.expect("count works"),
            2
        );
        let demoted_with_peer = UserPatch {
            is_superuser: Some(false),
            ..UserPatch::default()
        };
        let saved = repo
            .update(admin.id, &demoted_with_peer)
            .await
            .expect("demotion allowed with peer");
        assert!(!saved.is_superuser);
        assert_eq!(
            repo.count_active_superusers().await.expect("count works"),
            1
        );
        assert_eq!(
            repo.get_active_superuser()
                .await
                .expect("lookup works")
                .expect("second admin is active")
                .id,
            second.id
        );
        database.close().await;
    }

    #[tokio::test]
    async fn delete_guards_last_active_superuser_and_reports_missing() {
        let (database, _dir) = test_database("user-delete").await;
        let repo = UserRepo::new(database.pool().clone());
        let admin = repo
            .create(&new_user("admin", true, true))
            .await
            .expect("admin is created");
        assert!(matches!(
            repo.delete(admin.id).await,
            Err(StorageError::LastActiveSuperuser)
        ));
        assert!(
            repo.get_by_id(admin.id)
                .await
                .expect("lookup works")
                .is_some()
        );

        let second = repo
            .create(&new_user("second", true, true))
            .await
            .expect("second admin is created");
        assert!(repo.delete(second.id).await.expect("delete works"));
        assert!(!repo.delete(second.id).await.expect("delete works"));
        assert!(matches!(
            repo.delete(admin.id).await,
            Err(StorageError::LastActiveSuperuser)
        ));
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_deletes_preserve_one_active_superuser() {
        let dir = temp_dir("user-concurrent-delete");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        let repo = UserRepo::new(database.pool().clone());
        let first = repo
            .create(&new_user("admin-one", true, true))
            .await
            .expect("first admin is created");
        let second = repo
            .create(&new_user("admin-two", true, true))
            .await
            .expect("second admin is created");

        let first_repo = repo.clone();
        let second_repo = repo.clone();
        let (first_result, second_result) =
            tokio::join!(first_repo.delete(first.id), second_repo.delete(second.id));

        let outcomes = [first_result, second_result];
        let deleted = outcomes
            .iter()
            .filter(|result| matches!(result, Ok(true)))
            .count();
        let guarded = outcomes
            .iter()
            .filter(|result| matches!(result, Err(StorageError::LastActiveSuperuser)))
            .count();
        assert_eq!(deleted, 1, "exactly one concurrent delete succeeds");
        assert_eq!(guarded, 1, "the other delete preserves the last superuser");
        assert_eq!(
            repo.count_active_superusers().await.expect("count works"),
            1
        );
        database.close().await;
    }

    #[tokio::test]
    async fn initialize_is_atomic_and_persists_api_token() {
        let (database, _dir) = test_database("user-initialize").await;
        let repo = UserRepo::new(database.pool().clone());
        let config = SystemConfigRepo::new(database.pool().clone());
        let admin = new_user("admin", true, true);

        assert_eq!(
            repo.initialize(&admin, "{{SECRET_5q2v9x7m}}")
                .await
                .expect("first initialization succeeds"),
            InitializationOutcome::Initialized
        );
        assert!(repo.has_users().await.expect("has_users works"));
        assert_eq!(
            config.get("API_TOKEN").await.expect("config lookup works"),
            Some(json!("{{SECRET_5q2v9x7m}}"))
        );
        let created = repo
            .get_by_name("admin")
            .await
            .expect("lookup works")
            .expect("admin exists");
        assert!(created.is_active && created.is_superuser);

        assert_eq!(
            repo.initialize(
                &new_user("other-admin", true, true),
                "another-api-key-value"
            )
            .await
            .expect("second initialization is rejected"),
            InitializationOutcome::AlreadyInitialized
        );
        assert_eq!(repo.count().await.expect("count works"), 1);
        assert_eq!(
            config.get("API_TOKEN").await.expect("config lookup works"),
            Some(json!("{{SECRET_5q2v9x7m}}"))
        );
        database.close().await;
    }
    #[tokio::test]
    async fn partial_update_preserves_omitted_fields_and_supports_explicit_clear() {
        let (database, _dir) = test_database("user-patch").await;
        let repo = UserRepo::new(database.pool().clone());
        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user is created");
        let mut seeded = new_user("alice", false, true);
        seeded.email = Some("alice@example.com".to_owned());
        seeded.avatar = Some("avatar.png".to_owned());
        let saved = repo
            .update(
                created.id,
                &UserPatch {
                    email: Some(seeded.email.clone()),
                    avatar: Some(seeded.avatar.clone()),
                    ..UserPatch::default()
                },
            )
            .await
            .expect("seed update succeeds");
        assert_eq!(saved.email.as_deref(), Some("alice@example.com"));
        assert_eq!(saved.avatar.as_deref(), Some("avatar.png"));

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
        assert_eq!(updated.email.as_deref(), Some("alice@example.com"));
        assert_eq!(updated.avatar.as_deref(), Some("avatar.png"));
        assert_eq!(updated.hashed_password, created.hashed_password);
        assert_eq!(updated.otp_secret, created.otp_secret);
        assert_eq!(updated.permissions, created.permissions);
        assert_eq!(updated.is_active, created.is_active);
        assert_eq!(updated.is_superuser, created.is_superuser);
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
        assert_eq!(cleared.name, "renamed");
        assert_eq!(cleared.hashed_password, created.hashed_password);
        assert_eq!(cleared.otp_secret, created.otp_secret);

        let missing = repo
            .update(
                9_999,
                &UserPatch {
                    name: Some("nobody".to_owned()),
                    ..UserPatch::default()
                },
            )
            .await;
        assert!(matches!(missing, Err(StorageError::UserNotFound(9_999))));
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_password_reset_and_profile_update_do_not_clobber_each_other() {
        let (database, _dir) = test_database("user-concurrent-update").await;
        let repo = UserRepo::new(database.pool().clone());
        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user is created");
        let password_patch = UserPatch {
            hashed_password: Some("$argon2id$reset-password-hash".to_owned()),
            ..UserPatch::default()
        };
        let profile_patch = UserPatch {
            name: Some("alice-renamed".to_owned()),
            settings: Some(json!({"theme": "light"})),
            ..UserPatch::default()
        };
        let (password_result, profile_result) = tokio::join!(
            repo.update(created.id, &password_patch),
            repo.update(created.id, &profile_patch)
        );
        let password_saved = password_result.expect("password reset succeeds");
        let profile_saved = profile_result.expect("profile update succeeds");
        assert_eq!(
            password_saved.hashed_password.as_deref(),
            Some("$argon2id$reset-password-hash")
        );
        assert_eq!(profile_saved.name, "alice-renamed");
        assert_eq!(profile_saved.settings, json!({"theme": "light"}));

        let final_user = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("user exists");
        assert_eq!(
            final_user.hashed_password.as_deref(),
            Some("$argon2id$reset-password-hash")
        );
        assert_eq!(final_user.name, "alice-renamed");
        assert_eq!(final_user.settings, json!({"theme": "light"}));
        assert_eq!(final_user.permissions, created.permissions);
        assert_eq!(final_user.email, created.email);
        assert_eq!(final_user.otp_secret, created.otp_secret);
        database.close().await;
    }

    #[tokio::test]
    async fn debug_output_redacts_user_credentials() {
        let (database, _dir) = test_database("user-debug").await;
        let repo = UserRepo::new(database.pool().clone());
        let created = repo
            .create(&new_user("alice", false, true))
            .await
            .expect("user is created");
        let rendered = format!("{created:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("$argon2id$test-hash"));
        assert!(!rendered.contains("otp-secret-value"));
        let patch = UserPatch {
            hashed_password: Some("$argon2id$patch-secret".to_owned()),
            otp_secret: Some("patch-otp-secret".to_owned()),
            ..UserPatch::default()
        };
        let rendered_patch = format!("{patch:?}");
        assert!(!rendered_patch.contains("$argon2id$patch-secret"));
        assert!(!rendered_patch.contains("patch-otp-secret"));
        database.close().await;
    }
}
