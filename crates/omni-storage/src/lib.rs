//! OmniPilot 持久化层。
//!
//! 提供 SQLite WAL 连接池与迁移、用户/系统设置/站点仓储、Argon2 密码哈希、
//! 全凭据 AEAD 静态加密与基于 `moka` 的有界缓存封装。所有数据库访问均通过
//! 参数绑定，不拼接外部输入。

mod builtin_module;
mod cache;
mod clock;
mod credential_migration;
mod database;
mod download_task;
mod downloader;
mod error;
mod library;
mod mcp;
mod media_server;
mod metadata_cache;
mod notification;
mod password;
mod playback_throttle;
mod priority_profile;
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
mod webhook;

pub use builtin_module::{
    BUILTIN_MODULE_IDS, BuiltinModulePatch, BuiltinModuleRecord, BuiltinModuleRepo,
    MAX_MODULE_INTERVAL_SECS, MAX_MODULE_SUMMARY_BYTES, MIN_MODULE_INTERVAL_SECS,
    is_builtin_module_id,
};
pub use cache::BoundedCache;
pub use clock::unix_now;
pub use database::{Database, DbPools};
pub use download_task::{
    DownloadStatus, DownloadTaskPatch, DownloadTaskRecord, DownloadTaskRepo, NewDownloadTask,
};
pub use downloader::{
    DownloaderKind, DownloaderPatch, DownloaderPathMapping, DownloaderRecord, DownloaderRepo,
    NewDownloader, validate_downloader_base_url, validate_path_mappings,
};
pub use error::StorageError;
pub use library::{
    AbsSession, AbsSessionRepo, AudiobookProgress, AudiobookProgressRepo, AuthenticatedAbsSession,
    AuthenticatedEmbySession, Chapter, DEFAULT_ABS_SESSION_TTL_SECS, DEFAULT_EMBY_SESSION_TTL_SECS,
    EmbySession, EmbySessionRepo, EmbyUser, IssuedAbsSession, IssuedEmbySession,
    LIBRARY_UPSERT_BATCH_SIZE, LibraryCounts, LibraryIdentityUpdate, LibraryItem,
    LibraryItemFilter, LibraryItemType, LibraryRepo, LibraryRoot, LibraryRootKind,
    LibraryRootPatch, LibrarySort, LibrarySubtitle, LibrarySubtitlePatch, LibrarySubtitleRepo,
    MAX_ABS_SESSIONS_PER_USER, Markers, MediaStream, MediaStreamType, MusicAlbumListKind,
    MusicAlbumListQuery, MusicAlbumStats, MusicArtistSummary, MusicSongEntry, NewAbsSession,
    NewEmbySession, NewLibraryItem, NewLibraryRoot, NewLibrarySubtitle, PlayStateRepo, ResumeEntry,
    SubsonicCredential, SubsonicCredentialRepo, SubsonicStarRepo, UserPlayState,
    virtual_season_path, virtual_series_path,
};
pub use mcp::{
    MCP_AUDIT_ANON_MAX_ROWS, MCP_AUDIT_AUTH_MAX_ROWS, MCP_AUDIT_MAX_ROWS, McpApiKeyRecord,
    McpApiKeyRepo, McpAuditRecord, McpAuditRepo, NewMcpApiKey, NewMcpAuditLog,
};
pub use media_server::{
    MediaServerKind, MediaServerOption, MediaServerPatch, MediaServerRecord, MediaServerRepo,
    NewMediaServer, validate_media_server_base_url,
};
pub use metadata_cache::{
    CacheEntry, DEFAULT_METADATA_CACHE_MAX_ENTRIES, DEFAULT_METADATA_CACHE_MAX_PAYLOAD_BYTES,
    MetadataCacheRepo,
};
pub use notification::{
    NewNotificationChannel, NotificationChannelPatch, NotificationChannelRecord,
    NotificationChannelRepo, NotificationKind, SUPPORTED_EVENT_NAMES, validate_event_names,
};
pub use password::{hash_password, verify_password};
pub use playback_throttle::{
    MAX_COOLDOWN_SECS, MAX_THROTTLE_DOWNLOADER_IDS, MAX_THROTTLE_KIB, MAX_THROTTLE_WRITTEN,
    MIN_COOLDOWN_SECS, PlaybackThrottleConfig, PlaybackThrottleConfigPatch, PlaybackThrottleRepo,
    PlaybackThrottleState, ThrottleLedger, validate_downloader_ids,
};
pub use priority_profile::{
    MAX_PRIORITY_DESCRIPTION_CHARS, MAX_PRIORITY_NAME_CHARS, MAX_PRIORITY_PROFILES,
    MAX_PRIORITY_RULES_BYTES, NewPriorityProfile, PriorityProfilePatch, PriorityProfileRecord,
    PriorityProfileRepo,
};
pub use site::{
    CookieSyncChange, NewSite, SiteCookieState, SitePatch, SiteRecord, SiteRepo, normalize_domain,
};
pub use site_statistic::{MAX_STAT_SAMPLES, SiteStatisticRecord, SiteStatisticRepo};
pub use subscription::{
    CheckStateUpdate, MAX_CHECK_INTERVAL_SECS, MAX_DOWNLOADED_EPISODES, MAX_EPISODE_NUMBER,
    MAX_EPISODE_OFFSET, MAX_SUBSCRIPTION_SITE_IDS, MAX_TOTAL_EPISODES, MIN_CHECK_INTERVAL_SECS,
    NewSubscription, SubscriptionPatch, SubscriptionRecord, SubscriptionRepo, SubscriptionStatus,
    validate_episode_offset,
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
pub use webhook::{
    MAX_WEBHOOK_TIMEOUT_SECS, MIN_WEBHOOK_TIMEOUT_SECS, NewWebhook, WebhookPatch, WebhookRecord,
    WebhookRepo, validate_webhook_url,
};
