//! OmniPilot 持久化层。
//!
//! 提供 SQLite WAL 连接池与迁移、用户/系统配置仓储、Argon2 密码哈希以及
//! 基于 `moka` 的有界缓存封装。所有数据库访问均通过参数绑定，不拼接外部输入。

mod cache;
mod clock;
mod database;
mod error;
mod metadata_cache;
mod password;
mod site;
mod site_statistic;
mod system_config;
#[cfg(test)]
mod test_support;
mod user;
pub mod vault;

pub use cache::BoundedCache;
pub use database::Database;
pub use error::StorageError;
pub use metadata_cache::{
    CacheEntry, DEFAULT_METADATA_CACHE_MAX_ENTRIES, DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
    MetadataCacheRepo,
};
pub use password::{hash_password, verify_password};
pub use site::{NewSite, SitePatch, SiteRecord, SiteRepo, normalize_domain};
pub use site_statistic::{MAX_STAT_SAMPLES, SiteStatisticRecord, SiteStatisticRepo};
pub use system_config::SystemConfigRepo;
pub use user::{InitializationOutcome, NewUser, User, UserList, UserPatch, UserRepo};
pub use vault::CredentialVault;
