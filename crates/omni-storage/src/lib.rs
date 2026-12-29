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
mod media_server;
mod metadata_cache;
mod password;
mod site;
mod site_statistic;
mod subscription;
mod system_settings;
#[cfg(test)]
mod test_support;
mod transfer_record;
mod user;
pub mod vault;
mod watch_directory;

pub use cache::BoundedCache;
pub use clock::unix_now;
pub use database::Database;
pub use download_task::{
    DownloadStatus, DownloadTaskPatch, DownloadTaskRecord, DownloadTaskRepo, NewDownloadTask,
};
pub use downloader::{
    DownloaderKind, DownloaderPatch, DownloaderRecord, DownloaderRepo, NewDownloader,
    validate_downloader_base_url,
};
pub use error::StorageError;
pub use media_server::{
    MediaServerKind, MediaServerOption, MediaServerPatch, MediaServerRecord, MediaServerRepo,
    NewMediaServer, validate_media_server_base_url,
};
pub use metadata_cache::{
    CacheEntry, DEFAULT_METADATA_CACHE_MAX_ENTRIES, DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
    MetadataCacheRepo,
};
pub use password::{hash_password, verify_password};
pub use site::{NewSite, SitePatch, SiteRecord, SiteRepo, normalize_domain};
pub use site_statistic::{MAX_STAT_SAMPLES, SiteStatisticRecord, SiteStatisticRepo};
pub use subscription::{
    CheckStateUpdate, MAX_CHECK_INTERVAL_SECS, MAX_DOWNLOADED_EPISODES, MAX_EPISODE_NUMBER,
    MAX_SUBSCRIPTION_SITE_IDS, MAX_TOTAL_EPISODES, MIN_CHECK_INTERVAL_SECS, NewSubscription,
    SubscriptionPatch, SubscriptionRecord, SubscriptionRepo, SubscriptionStatus,
};
pub use system_settings::{
    PUBLIC_SETTING_KEYS, SystemSettingsRepo, is_public_setting_key, is_sensitive_setting_key,
    validate_setting_key,
};
pub use transfer_record::{
    NewTransferRecord, TransferRecord, TransferRecordPatch, TransferRecordRepo, TransferStatus,
};
pub use user::{InitializationOutcome, NewUser, User, UserList, UserPatch, UserRepo};
pub use vault::CredentialVault;
pub use watch_directory::{
    MEDIA_EXTENSIONS, NewWatchDirectory, OverwriteMode, TransferMode, WatchDirectoryPatch,
    WatchDirectoryRecord, WatchDirectoryRepo, validate_rename_template, validate_watch_path,
    watch_paths_overlap,
};
