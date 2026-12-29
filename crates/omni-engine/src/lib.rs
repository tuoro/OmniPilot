//! OmniPilot 业务引擎。
//!
//! 提供站点搜索子系统 [`search`]：标题/媒体资源搜索的流式编排、确定性评分、
//! 去重、最近搜索上下文缓存与站点种子缓存。

pub mod download;
pub mod nfo;
pub mod search;
pub mod subscribe;
pub mod transfer;
pub mod watcher;

pub use download::{
    DownloadError, DownloadListResult, DownloadService, DownloadSubmission, DownloaderTestResult,
    DownloaderWarning, LiveDownload, LiveDownloadQuery, MAX_LIVE_DOWNLOADERS, MAX_LIVE_ITEMS,
    SubmitDownloadInput, UpdateDownloadInput,
};
pub use nfo::{NfoError, artwork_paths, artwork_url, build_nfo_xml, nfo_path_for};
pub use search::{
    MediaSearchQuery, ScoreBreakdown, SearchContext, SearchDiagnosticCounts,
    SearchDiagnosticRejection, SearchDiagnosticSite, SearchDiagnosticTiming,
    SearchDiagnosticWarning, SearchDiagnostics, SearchEngine, SearchError, SearchLastContext,
    SearchOutcome, SearchQuery, SearchResultCache, SearchSourcePage, SearchStream,
    SearchStreamEvent, TorrentCache, TorrentCacheData, TorrentCacheItem, TorrentInfo,
    TorrentReidentifyData, dedup_key, normalize_title_for_match, score_context,
};
pub use subscribe::{
    DEFAULT_SCHEDULER_BATCH, DEFAULT_SCHEDULER_CONCURRENCY, DEFAULT_SCHEDULER_TICK, SubscribeError,
    SubscriptionCheckResult, SubscriptionScheduler, SubscriptionService,
};
pub use transfer::{
    MAX_TRANSFER_CONCURRENCY, MEDIA_EXTENSIONS, TransferError, TransferService, is_media_file_name,
    is_temporary_name,
};
pub use watcher::{
    DEFAULT_DEBOUNCE, DirectoryWatcher, MAX_PENDING_PATHS, MAX_SCAN_FILES, MAX_WATCH_QUEUE,
    ScanResult, WatcherError,
};
