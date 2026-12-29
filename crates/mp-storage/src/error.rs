use thiserror::Error;

/// 持久化层统一错误类型。
#[derive(Debug, Error)]
pub enum StorageError {
    /// SQLite 驱动或查询错误。
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    /// 用户名违反唯一约束。
    #[error("user name already exists: {0}")]
    UserNameConflict(String),
    /// 变更会导致系统不再存在启用的超级管理员。
    #[error("at least one active superuser must remain")]
    LastActiveSuperuser,
    /// 按 ID 未找到用户。
    #[error("user not found: {0}")]
    UserNotFound(i64),
    /// 持久化 JSON 或输入数据不合法。
    #[error("invalid data: {0}")]
    InvalidData(String),
    /// 密码哈希生成失败。
    #[error("password hashing failed: {0}")]
    PasswordHash(String),
}
