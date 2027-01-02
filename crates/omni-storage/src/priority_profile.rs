//! 资源优先级方案仓储：命名方案（硬过滤 + 评分权重 + 自定义加减分）持久化。
//!
//! `rules_json` 以强类型校验后的 JSON 文本保存，硬上限 16 KiB；名称不区分
//! 大小写唯一；全局默认方案由部分唯一索引保证至多一个。创建/更新切换默认
//! 方案与 64 套上限检查都在同一个 `BEGIN IMMEDIATE` 事务内原子完成。

use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

const PROFILE_COLUMNS: &str =
    "id, name, description, is_default, rules_json, created_at, updated_at";

/// 优先级方案硬上限（含内置方案）。
pub const MAX_PRIORITY_PROFILES: usize = 64;
/// `rules_json` 字节硬上限（16 KiB）。
pub const MAX_PRIORITY_RULES_BYTES: usize = 16 * 1024;
/// 方案名称最大字符数。
pub const MAX_PRIORITY_NAME_CHARS: usize = 64;
/// 方案描述最大字符数。
pub const MAX_PRIORITY_DESCRIPTION_CHARS: usize = 256;

/// 内置默认方案规则：Balanced 4K 使用引擎默认权重（缺省字段由 serde default 补齐）。
const BALANCED_4K_RULES: &str = r#"{"filter":{},"weights":{},"custom_rules":[]}"#;
/// 内置默认方案规则：Freeleech First 拉高免费/2xFree 权重并排除 H&R。
const FREELEECH_FIRST_RULES: &str = r#"{"filter":{"exclude_hr":true},"weights":{"promotion_free":900,"promotion_2x_free":1000},"custom_rules":[]}"#;
/// 内置默认方案规则：1080p Light 仅保留 1080p WEB-DL/BluRay 且体积不超过 20 GB。
const LIGHT_1080P_RULES: &str = r#"{"filter":{"resolutions":["1080p"],"video_sources":["web_dl","bluray"],"max_size_gb":20.0,"exclude_hr":true},"weights":{},"custom_rules":[]}"#;

/// 优先级方案记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityProfileRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 方案名称（不区分大小写唯一）。
    pub name: String,
    /// 方案描述。
    pub description: String,
    /// 是否为全局默认方案。
    pub is_default: bool,
    /// 强类型校验后的规则 JSON 文本（≤ 16 KiB）。
    pub rules_json: String,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建优先级方案所需字段。
#[derive(Debug, Clone)]
pub struct NewPriorityProfile {
    /// 方案名称。
    pub name: String,
    /// 方案描述。
    pub description: String,
    /// 是否为全局默认方案。
    pub is_default: bool,
    /// 规则 JSON 文本。
    pub rules_json: String,
}

/// 优先级方案部分更新补丁（`None` 表示保留原值）。
#[derive(Debug, Clone, Default)]
pub struct PriorityProfilePatch {
    /// 新名称。
    pub name: Option<String>,
    /// 新描述。
    pub description: Option<String>,
    /// 新默认标记。
    pub is_default: Option<bool>,
    /// 新规则 JSON 文本。
    pub rules_json: Option<String>,
}

fn validate_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_PRIORITY_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "priority profile name must be 1 to {MAX_PRIORITY_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "priority profile name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_description(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_PRIORITY_DESCRIPTION_CHARS {
        return Err(StorageError::InvalidData(format!(
            "priority profile description exceeds {MAX_PRIORITY_DESCRIPTION_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "priority profile description must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_rules_json(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "priority profile rules_json must not be empty".to_owned(),
        ));
    }
    if trimmed.len() > MAX_PRIORITY_RULES_BYTES {
        return Err(StorageError::InvalidData(format!(
            "priority profile rules_json exceeds {MAX_PRIORITY_RULES_BYTES} bytes"
        )));
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|error| {
        StorageError::InvalidData(format!("priority profile rules_json is invalid: {error}"))
    })?;
    if !value.is_object() {
        return Err(StorageError::InvalidData(
            "priority profile rules_json must be a JSON object".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn map_conflict_error(error: sqlx::Error) -> StorageError {
    if matches!(&error, sqlx::Error::Database(database_error) if database_error.is_unique_violation())
    {
        StorageError::Conflict("priority profile name already exists".to_owned())
    } else {
        StorageError::Database(error)
    }
}

fn profile_from_row(row: &SqliteRow) -> Result<PriorityProfileRecord, StorageError> {
    let is_default: i64 = row.try_get("is_default")?;
    Ok(PriorityProfileRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        is_default: is_default != 0,
        rules_json: row.try_get("rules_json")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// 优先级方案仓储，对应 `priority_profiles` 表。
#[derive(Debug, Clone)]
pub struct PriorityProfileRepo {
    pools: DbPools,
}

impl PriorityProfileRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 仅在表为空时写入 3 套内置方案（Balanced 4K 为全局默认）。
    ///
    /// 返回是否实际写入。已有任何方案（用户删除或改造过）时绝不覆盖。
    pub async fn ensure_defaults(&self) -> Result<bool, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM priority_profiles")
            .fetch_one(&mut *transaction)
            .await?;
        if count != 0 {
            transaction.commit().await?;
            return Ok(false);
        }
        let now = unix_now();
        let seeds: [(&str, &str, bool, &str); 3] = [
            (
                "Balanced 4K",
                "默认权重：画质、片源、HDR、语言、促销与健康度均衡评分",
                true,
                BALANCED_4K_RULES,
            ),
            (
                "Freeleech First",
                "免费/2xFree 优先，排除 H&R 种子",
                false,
                FREELEECH_FIRST_RULES,
            ),
            (
                "1080p Light",
                "仅 1080p WEB-DL/BluRay，体积不超过 20 GB，排除 H&R",
                false,
                LIGHT_1080P_RULES,
            ),
        ];
        for (name, description, is_default, rules_json) in seeds {
            sqlx::query(
                "INSERT INTO priority_profiles \
                 (name, description, is_default, rules_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(name)
            .bind(description)
            .bind(i64::from(is_default))
            .bind(rules_json)
            .bind(now)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(true)
    }

    /// 1-based 分页返回全部方案与总数（按主键升序）。
    pub async fn list_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<PriorityProfileRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM priority_profiles")
            .fetch_one(self.pools.read())
            .await?;
        let sql = format!(
            "SELECT {PROFILE_COLUMNS} FROM priority_profiles ORDER BY id ASC LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let items = rows
            .iter()
            .map(profile_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, u64::try_from(total).unwrap_or(0)))
    }

    /// 按主键查询方案。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<PriorityProfileRecord>, StorageError> {
        let sql = format!("SELECT {PROFILE_COLUMNS} FROM priority_profiles WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(profile_from_row).transpose()
    }

    /// 查询当前全局默认方案（无默认方案时返回 `None`）。
    pub async fn get_default(&self) -> Result<Option<PriorityProfileRecord>, StorageError> {
        let sql =
            format!("SELECT {PROFILE_COLUMNS} FROM priority_profiles WHERE is_default = 1 LIMIT 1");
        let row = sqlx::query(&sql).fetch_optional(self.pools.read()).await?;
        row.as_ref().map(profile_from_row).transpose()
    }

    /// 当前方案总数。
    pub async fn count(&self) -> Result<u64, StorageError> {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM priority_profiles")
            .fetch_one(self.pools.read())
            .await?;
        Ok(u64::try_from(total).unwrap_or(0))
    }

    /// 创建方案；超过 64 套上限或名称冲突返回 [`StorageError::Conflict`]。
    ///
    /// `is_default = true` 时在同一事务内先清除旧默认方案，保证至多一个默认。
    pub async fn create(
        &self,
        profile: &NewPriorityProfile,
    ) -> Result<PriorityProfileRecord, StorageError> {
        let name = validate_name(&profile.name)?;
        let description = validate_description(&profile.description)?;
        let rules_json = validate_rules_json(&profile.rules_json)?;
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM priority_profiles")
            .fetch_one(&mut *transaction)
            .await?;
        if count >= i64::try_from(MAX_PRIORITY_PROFILES).unwrap_or(i64::MAX) {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(format!(
                "priority profile limit reached (max {MAX_PRIORITY_PROFILES})"
            )));
        }
        let now = unix_now();
        if profile.is_default {
            sqlx::query(
                "UPDATE priority_profiles SET is_default = 0, updated_at = ? WHERE is_default = 1",
            )
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        }
        let result = sqlx::query(
            "INSERT INTO priority_profiles \
             (name, description, is_default, rules_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&name)
        .bind(&description)
        .bind(i64::from(profile.is_default))
        .bind(&rules_json)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(map_conflict_error)?;
        let id = result.last_insert_rowid();
        let sql = format!("SELECT {PROFILE_COLUMNS} FROM priority_profiles WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = profile_from_row(&row)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新方案；不存在返回 `Ok(None)`。
    pub async fn update(
        &self,
        id: i64,
        patch: &PriorityProfilePatch,
    ) -> Result<Option<PriorityProfileRecord>, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let sql = format!("SELECT {PROFILE_COLUMNS} FROM priority_profiles WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let existing = profile_from_row(&row)?;
        let name = match patch.name.as_deref() {
            Some(raw) => validate_name(raw)?,
            None => existing.name,
        };
        let description = match patch.description.as_deref() {
            Some(raw) => validate_description(raw)?,
            None => existing.description,
        };
        let rules_json = match patch.rules_json.as_deref() {
            Some(raw) => validate_rules_json(raw)?,
            None => existing.rules_json,
        };
        let is_default = patch.is_default.unwrap_or(existing.is_default);
        let now = unix_now().max(existing.updated_at.saturating_add(1));
        if is_default && !existing.is_default {
            sqlx::query(
                "UPDATE priority_profiles SET is_default = 0, updated_at = ? \
                 WHERE is_default = 1 AND id <> ?",
            )
            .bind(now)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        }
        let result = sqlx::query(
            "UPDATE priority_profiles SET name = ?, description = ?, is_default = ?, \
             rules_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&name)
        .bind(&description)
        .bind(i64::from(is_default))
        .bind(&rules_json)
        .bind(now)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(map_conflict_error)?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {PROFILE_COLUMNS} FROM priority_profiles WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => profile_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按主键删除方案；订阅绑定由外键 `ON DELETE SET NULL` 自动置空。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM priority_profiles WHERE id = ?")
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::database::Database;
    use crate::test_support::test_database;

    fn seed(name: &str, is_default: bool) -> NewPriorityProfile {
        NewPriorityProfile {
            name: name.to_owned(),
            description: String::new(),
            is_default,
            rules_json: r#"{"filter":{},"weights":{},"custom_rules":[]}"#.to_owned(),
        }
    }

    #[tokio::test]
    async fn migration_0009_creates_table_columns_and_indexes() {
        let (database, _dir) = test_database("profile-migration").await;
        let pool = database.pool();
        let version: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 9 AND success = 1",
        )
        .fetch_one(pool)
        .await
        .expect("migration row");
        assert_eq!(version, 1);
        let table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'priority_profiles'",
        )
        .fetch_one(pool)
        .await
        .expect("table exists");
        assert_eq!(table, 1);
        let index: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'index' AND name = 'ux_priority_profiles_default'",
        )
        .fetch_one(pool)
        .await
        .expect("index exists");
        assert_eq!(index, 1);
        let column: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('subscriptions') \
             WHERE name = 'priority_profile_id'",
        )
        .fetch_one(pool)
        .await
        .expect("column exists");
        assert_eq!(column, 1);
    }

    #[tokio::test]
    async fn ensure_defaults_seeds_three_profiles_only_when_empty() {
        let (database, _dir) = test_database("profile-defaults").await;
        let repo = PriorityProfileRepo::new(database.pool().clone());
        assert!(repo.ensure_defaults().await.expect("seed"));
        assert!(!repo.ensure_defaults().await.expect("idempotent"));
        let (items, total) = repo.list_page(1, 20).await.expect("list");
        assert_eq!(total, 3);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].name, "Balanced 4K");
        assert!(items[0].is_default);
        assert_eq!(items[1].name, "Freeleech First");
        assert!(!items[1].is_default);
        assert_eq!(items[2].name, "1080p Light");
        assert!(!items[2].is_default);
        let default = repo.get_default().await.expect("default").expect("some");
        assert_eq!(default.id, items[0].id);
        // 用户删除后重启（再次 ensure_defaults）不会被强行覆盖。
        assert!(repo.delete(items[0].id).await.expect("delete"));
        assert!(!repo.ensure_defaults().await.expect("not empty"));
        assert_eq!(repo.count().await.expect("count"), 2);
        assert!(repo.get_default().await.expect("default").is_none());
    }

    #[tokio::test]
    async fn create_enforces_sixty_four_limit_and_unique_names() {
        let (database, _dir) = test_database("profile-limit").await;
        let repo = PriorityProfileRepo::new(database.pool().clone());
        for index in 0..MAX_PRIORITY_PROFILES {
            repo.create(&seed(&format!("profile-{index}"), index == 0))
                .await
                .expect("within limit");
        }
        let error = repo
            .create(&seed("overflow", false))
            .await
            .expect_err("limit enforced");
        assert!(matches!(error, StorageError::Conflict(_)));
        let duplicate = repo
            .create(&seed("PROFILE-0", false))
            .await
            .expect_err("name unique");
        assert!(matches!(duplicate, StorageError::Conflict(_)));
        // 删除一条后可再次创建。
        let (items, _) = repo.list_page(1, 100).await.expect("list");
        assert!(repo.delete(items[0].id).await.expect("delete"));
        repo.create(&seed("replacement", false))
            .await
            .expect("slot freed");
    }

    #[tokio::test]
    async fn create_update_delete_switch_default_atomically() {
        let (database, _dir) = test_database("profile-switch").await;
        let repo = PriorityProfileRepo::new(database.pool().clone());
        let first = repo
            .create(&seed("first", true))
            .await
            .expect("create first");
        let second = repo
            .create(&seed("second", false))
            .await
            .expect("create second");
        assert!(first.is_default);
        let updated = repo
            .update(
                second.id,
                &PriorityProfilePatch {
                    is_default: Some(true),
                    ..PriorityProfilePatch::default()
                },
            )
            .await
            .expect("update")
            .expect("exists");
        assert!(updated.is_default);
        let reloaded = repo.get_by_id(first.id).await.expect("get").expect("first");
        assert!(!reloaded.is_default);
        let default = repo.get_default().await.expect("default").expect("some");
        assert_eq!(default.id, second.id);
        // 清空默认后无默认方案。
        let cleared = repo
            .update(
                second.id,
                &PriorityProfilePatch {
                    is_default: Some(false),
                    ..PriorityProfilePatch::default()
                },
            )
            .await
            .expect("clear")
            .expect("exists");
        assert!(!cleared.is_default);
        assert!(repo.get_default().await.expect("default").is_none());
        assert!(repo.delete(first.id).await.expect("delete"));
        assert!(!repo.delete(first.id).await.expect("already deleted"));
    }

    #[tokio::test]
    async fn concurrent_default_switches_leave_exactly_one_default() {
        let (database, _dir) = test_database("profile-concurrent").await;
        let repo = Arc::new(PriorityProfileRepo::new(database.pool().clone()));
        let mut ids = Vec::new();
        for index in 0..8 {
            let created = repo
                .create(&seed(&format!("concurrent-{index}"), index == 0))
                .await
                .expect("create");
            ids.push(created.id);
        }
        let mut handles = Vec::new();
        for (index, id) in ids.iter().copied().enumerate() {
            let repo = Arc::clone(&repo);
            handles.push(tokio::spawn(async move {
                repo.update(
                    id,
                    &PriorityProfilePatch {
                        is_default: Some(true),
                        ..PriorityProfilePatch::default()
                    },
                )
                .await
                .map(|updated| (index, updated))
            }));
        }
        for handle in handles {
            let (_index, updated) = handle.await.expect("task joins").expect("update succeeds");
            assert!(updated.is_some(), "row exists");
        }
        let real_defaults: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM priority_profiles WHERE is_default = 1")
                .fetch_one(database.pool())
                .await
                .expect("count defaults");
        assert_eq!(real_defaults, 1);
        let default = repo.get_default().await.expect("default").expect("some");
        assert!(ids.contains(&default.id));
    }

    #[tokio::test]
    async fn rules_json_bounds_and_validation() {
        let (database, _dir) = test_database("profile-rules").await;
        let repo = PriorityProfileRepo::new(database.pool().clone());
        let too_large = "{\"a\":\"".to_owned() + &"x".repeat(MAX_PRIORITY_RULES_BYTES) + "\"}";
        let error = repo
            .create(&NewPriorityProfile {
                name: "big".to_owned(),
                description: String::new(),
                is_default: false,
                rules_json: too_large,
            })
            .await
            .expect_err("too large");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let error = repo
            .create(&NewPriorityProfile {
                name: "bad".to_owned(),
                description: String::new(),
                is_default: false,
                rules_json: "not json".to_owned(),
            })
            .await
            .expect_err("invalid json");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let error = repo
            .create(&NewPriorityProfile {
                name: "array".to_owned(),
                description: String::new(),
                is_default: false,
                rules_json: "[]".to_owned(),
            })
            .await
            .expect_err("object required");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let error = repo
            .create(&NewPriorityProfile {
                name: "   ".to_owned(),
                description: String::new(),
                is_default: false,
                rules_json: "{}".to_owned(),
            })
            .await
            .expect_err("name required");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let created = repo
            .create(&NewPriorityProfile {
                name: " ok ".to_owned(),
                description: " desc ".to_owned(),
                is_default: false,
                rules_json: " { } ".to_owned(),
            })
            .await
            .expect("valid");
        assert_eq!(created.name, "ok");
        assert_eq!(created.description, "desc");
        assert_eq!(created.rules_json, "{ }");
    }

    #[tokio::test]
    async fn deleting_profile_clears_subscription_binding() {
        use omni_core::MediaType;

        use crate::subscription::{
            NewSubscription, SubscriptionPatch, SubscriptionRepo, SubscriptionStatus,
        };
        use crate::user::{NewUser, UserRepo};
        use crate::vault::CredentialVault;

        let (database, _dir) = test_database("profile-fk").await;
        let vault = CredentialVault::generate().expect("vault");
        let users = UserRepo::new(database.pool().clone(), vault);
        let user = users
            .create(&NewUser {
                name: "owner".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user");
        let profiles = PriorityProfileRepo::new(database.pool().clone());
        let profile = profiles
            .create(&seed("bound", false))
            .await
            .expect("profile");
        let subscriptions = SubscriptionRepo::new(database.pool().clone());
        let created = subscriptions
            .create(&NewSubscription {
                user_id: user.id,
                title: "Show".to_owned(),
                media_type: MediaType::Tv,
                media_source: "tmdb".to_owned(),
                media_id: "1".to_owned(),
                year: None,
                season: Some(1),
                episode_offset: 0,
                total_episodes: None,
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids: Vec::new(),
                downloader_id: None,
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 3_600,
                next_check_at: Some(unix_now()),
                priority_profile_id: Some(profile.id),
            })
            .await
            .expect("subscription");
        assert_eq!(created.priority_profile_id, Some(profile.id));
        assert!(profiles.delete(profile.id).await.expect("delete"));
        let reloaded = subscriptions
            .get_by_id(created.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(reloaded.priority_profile_id, None);
        // 显式 PATCH 支持 Some(None) 清空绑定与 None 保留。
        let profile2 = profiles
            .create(&seed("bound-2", false))
            .await
            .expect("profile2");
        let bound = subscriptions
            .update(
                created.id,
                None,
                &SubscriptionPatch {
                    priority_profile_id: Some(Some(profile2.id)),
                    ..SubscriptionPatch::default()
                },
            )
            .await
            .expect("update")
            .expect("exists");
        assert_eq!(bound.priority_profile_id, Some(profile2.id));
        let kept = subscriptions
            .update(
                created.id,
                None,
                &SubscriptionPatch {
                    title: Some("Show Renamed".to_owned()),
                    ..SubscriptionPatch::default()
                },
            )
            .await
            .expect("update")
            .expect("exists");
        assert_eq!(kept.priority_profile_id, Some(profile2.id));
        let cleared = subscriptions
            .update(
                created.id,
                None,
                &SubscriptionPatch {
                    priority_profile_id: Some(None),
                    ..SubscriptionPatch::default()
                },
            )
            .await
            .expect("update")
            .expect("exists");
        assert_eq!(cleared.priority_profile_id, None);
        // 绑定不存在的方案必须返回 InvalidData 而不是外键 500。
        let error = subscriptions
            .create(&NewSubscription {
                user_id: user.id,
                title: "Show 2".to_owned(),
                media_type: MediaType::Tv,
                media_source: "tmdb".to_owned(),
                media_id: "2".to_owned(),
                year: None,
                season: Some(1),
                episode_offset: 0,
                total_episodes: None,
                downloaded_episodes: Vec::new(),
                quality_filter: None,
                resolution_filter: None,
                site_ids: Vec::new(),
                downloader_id: None,
                save_path: None,
                status: SubscriptionStatus::Active,
                check_interval_secs: 3_600,
                next_check_at: Some(unix_now()),
                priority_profile_id: Some(9_999),
            })
            .await
            .expect_err("missing profile");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let error = subscriptions
            .update(
                created.id,
                None,
                &SubscriptionPatch {
                    priority_profile_id: Some(Some(9_999)),
                    ..SubscriptionPatch::default()
                },
            )
            .await
            .expect_err("missing profile");
        assert!(matches!(error, StorageError::InvalidData(_)));
    }

    #[tokio::test]
    async fn database_init_on_memory_pool_is_usable() {
        let database = Database::init("sqlite::memory:", 1)
            .await
            .expect("memory database");
        let repo = PriorityProfileRepo::new(database.pool().clone());
        assert!(repo.ensure_defaults().await.expect("seed"));
        assert_eq!(repo.count().await.expect("count"), 3);
    }
}
