use thiserror::Error;

/// 持久化层统一错误类型。
#[derive(Debug, Error)]
pub enum StorageError {
    /// SQLite 驱动或查询错误。
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    /// SQLx 迁移执行失败。
    #[error("migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    /// 文件系统权限或密钥文件收紧失败。
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// 用户名违反唯一约束。
    #[error("user name already exists: {0}")]
    UserNameConflict(String),
    /// 站点域名违反 `site.domain` 唯一约束。
    #[error("site domain already exists: {0}")]
    SiteDomainConflict(String),
    /// 下载器名称违反不区分大小写的唯一约束。
    #[error("downloader name already exists: {0}")]
    DownloaderNameConflict(String),
    /// 资源状态冲突（例如下载任务已被其他用户占用）。
    #[error("conflict: {0}")]
    Conflict(String),
    /// 变更会导致系统不再存在启用的超级管理员。
    #[error("at least one active superuser must remain")]
    LastActiveSuperuser,
    /// 按 ID 未找到用户。
    #[error("user not found: {0}")]
    UserNotFound(i64),
    /// 未找到指定资源（媒体库根目录/条目等）。
    #[error("not found: {0}")]
    NotFound(String),
    /// 持久化 JSON 或输入数据不合法。
    #[error("invalid data: {0}")]
    InvalidData(String),
    /// 数据库中的持久化内容损坏（应按服务器内部错误处理，而不是输入校验错误）。
    #[error("corrupt data: {0}")]
    CorruptData(String),
    /// 密码哈希生成失败。
    #[error("password hashing failed: {0}")]
    PasswordHash(String),
    /// 凭据静态加密/解密失败（错误密钥、篡改、AAD 不匹配或格式非法）。
    #[error("credential encryption error: {0}")]
    Encryption(String),
    /// 缓存负载超过允许的最大字节数。
    #[error("cache payload too large: {actual} bytes exceeds limit of {limit} bytes")]
    PayloadTooLarge {
        /// 允许的最大字节数。
        limit: usize,
        /// 实际字节数。
        actual: usize,
    },
}
