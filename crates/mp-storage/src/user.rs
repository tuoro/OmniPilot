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
#[derive(Debug, Clone, PartialEq, Serialize)]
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
#[derive(Debug, Clone)]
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
        let total = self.count().await?;
        let rows = match (page, page_size) {
            (None, None) => {
                let sql = format!("SELECT {USER_COLUMNS} FROM \"user\" ORDER BY id");
                sqlx::query(&sql).fetch_all(&self.pool).await?
            }
            (page, page_size) => {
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
                let sql =
                    format!("SELECT {USER_COLUMNS} FROM \"user\" ORDER BY id LIMIT ? OFFSET ?");
                sqlx::query(&sql)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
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
            .execute(&self.pool)
            .await
            .map_err(|error| map_user_write_error(error, &new_user.name))?;
        let user_id = result.last_insert_rowid();
        self.get_by_id(user_id)
            .await?
            .ok_or(StorageError::UserNotFound(user_id))
    }

    /// 原子更新用户全部可变字段。
    ///
    /// 若更新会使最后一个启用的超级管理员失活或降权，返回
    /// [`StorageError::LastActiveSuperuser`] 并回滚。
    pub async fn update(&self, user: &User) -> Result<User, StorageError> {
        let permissions = encode_json(&user.permissions, "permissions")?;
        let settings = encode_json(&user.settings, "settings")?;

        let mut transaction = self.pool.begin().await?;
        sqlx::query(LOCK_SUPERUSERS)
            .execute(&mut *transaction)
            .await?;

        let existing_row = sqlx::query(SELECT_USER_BY_ID)
            .bind(user.id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(existing_row) = existing_row else {
            transaction.rollback().await?;
            return Err(StorageError::UserNotFound(user.id));
        };
        let existing = user_from_row(&existing_row)?;

        let removes_active_superuser =
            existing.is_active && existing.is_superuser && !(user.is_active && user.is_superuser);
        if removes_active_superuser {
            let administrators: i64 = sqlx::query_scalar(COUNT_ACTIVE_SUPERUSERS)
                .fetch_one(&mut *transaction)
                .await?;
            if administrators <= 1 {
                transaction.rollback().await?;
                return Err(StorageError::LastActiveSuperuser);
            }
        }

        let update_result = sqlx::query(UPDATE_USER)
            .bind(&user.name)
            .bind(&user.email)
            .bind(&user.hashed_password)
            .bind(user.is_active)
            .bind(user.is_superuser)
            .bind(&user.avatar)
            .bind(user.is_otp)
            .bind(&user.otp_secret)
            .bind(permissions)
            .bind(settings)
            .bind(user.id)
            .execute(&mut *transaction)
            .await;
        if let Err(error) = update_result {
            let _ = transaction.rollback().await;
            return Err(map_user_write_error(error, &user.name));
        }
        transaction.commit().await?;

        self.get_by_id(user.id)
            .await?
            .ok_or(StorageError::UserNotFound(user.id))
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

    use super::{InitializationOutcome, NewUser, UserRepo};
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

        let mut demoted = admin.clone();
        demoted.is_superuser = false;
        let result = repo.update(&demoted).await;
        assert!(matches!(result, Err(StorageError::LastActiveSuperuser)));
        let stored_admin = repo
            .get_by_id(admin.id)
            .await
            .expect("lookup works")
            .expect("admin exists");
        assert!(stored_admin.is_superuser);

        let mut updated = admin.clone();
        updated.name = "renamed-admin".to_owned();
        updated.email = None;
        updated.permissions = json!({"admin": true});
        updated.settings = json!({});
        let saved = repo.update(&updated).await.expect("update succeeds");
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
        let mut demoted_with_peer = admin.clone();
        demoted_with_peer.name = "renamed-admin".to_owned();
        demoted_with_peer.is_superuser = false;
        let saved = repo
            .update(&demoted_with_peer)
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
}
