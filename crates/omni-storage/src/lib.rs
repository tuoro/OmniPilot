//! OmniPilot 持久化层。
//!
//! 提供 SQLite WAL 连接池与迁移、用户/系统设置/站点仓储、Argon2 密码哈希、
//! 全凭据 AEAD 静态加密与基于 `moka` 的有界缓存封装。所有数据库访问均通过
//! 参数绑定，不拼接外部输入。

mod cache;
mod clock;
mod credential_migration;
mod database;
mod download_task;
mod downloader;
mod error;
mod metadata_cache;
mod password;
mod site;
mod site_statistic;
mod system_settings;
#[cfg(test)]
mod test_support;
mod user;
pub mod vault;

pub use cache::BoundedCache;
pub use database::Database;
pub use download_task::{
    DownloadStatus, DownloadTaskPatch, DownloadTaskRecord, DownloadTaskRepo, NewDownloadTask,
};
pub use downloader::{
    DownloaderKind, DownloaderPatch, DownloaderRecord, DownloaderRepo, NewDownloader,
    validate_downloader_base_url,
};
pub use error::StorageError;
pub use metadata_cache::{
    CacheEntry, DEFAULT_METADATA_CACHE_MAX_ENTRIES, DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
    MetadataCacheRepo,
};
pub use password::{hash_password, verify_password};
pub use site::{NewSite, SitePatch, SiteRecord, SiteRepo, normalize_domain};
pub use site_statistic::{MAX_STAT_SAMPLES, SiteStatisticRecord, SiteStatisticRepo};
pub use system_settings::{
    PUBLIC_SETTING_KEYS, SystemSettingsRepo, is_public_setting_key, is_sensitive_setting_key,
    validate_setting_key,
};
pub use user::{InitializationOutcome, NewUser, User, UserList, UserPatch, UserRepo};
pub use vault::CredentialVault;
