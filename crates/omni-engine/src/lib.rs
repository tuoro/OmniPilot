//! OmniPilot 业务引擎。
//!
//! 提供站点搜索子系统 [`search`]：标题/媒体资源搜索的流式编排、确定性评分、
//! 去重、最近搜索上下文缓存与站点种子缓存。

pub mod download;
pub mod library_safety;
mod managed;
pub mod nfo;
pub mod playback_throttle;
pub mod scrape;
pub mod search;
pub mod subscribe;
pub mod transfer;
pub mod watcher;

pub use download::{
    DownloadError, DownloadListResult, DownloadService, DownloadSubmission, DownloaderTestResult,
    DownloaderWarning, LiveDownload, LiveDownloadQuery, MAX_LIVE_DOWNLOADERS, MAX_LIVE_ITEMS,
    SubmitDownloadInput, UpdateDownloadInput,
};
pub use library_safety::{
    AffectedItem, CleanOrphansRequest, CleanOrphansResponse, CleanTorrentPlan, DeleteItemRequest,
    DeleteItemResponse, DeleteMode, LibrarySafetyError, LibrarySafetyService,
    MAX_CLEAN_MISSING_ITEMS, MAX_CLEAN_UNLINKED_TORRENTS, OrphanMissingItem, OrphanUnlinkedTorrent,
    OrphansResponse, RemovedTorrent, TorrentInfo as LibraryTorrentInfo,
    UnlinkedTorrentCleanRequest, collect_downloader_scan_state, scan_library_root_with_downloaders,
    unlink_local_media_file,
};
pub use nfo::{
    NfoError, artwork_paths, artwork_url, build_nfo_xml, build_tvshow_nfo_xml, nfo_path_for,
    tvshow_nfo_path,
};
pub use playback_throttle::{
    DEFAULT_CHECK_INTERVAL, DEFAULT_TICK_INTERVAL, DEFAULT_WAN_BITRATE_BPS, DIAG_CHECK_FAILED,
    DIAG_EXTERNAL_LIMIT_OVERRIDDEN, DIAG_THROUGHPUT_EXCEEDS_LIMIT, DIAG_UTP_OR_OVERHEAD_BYPASS,
    PlaybackThrottleDownloaderStatus, PlaybackThrottleError, PlaybackThrottlePreflightEntry,
    PlaybackThrottleService, PlaybackThrottleStatus, VERIFICATION_TOLERANCE_BYTES,
    VERIFICATION_TOLERANCE_FACTOR,
};
pub use scrape::{
    DEFAULT_SCRAPE_LIMIT, IdentifyRequest, MAX_ARTWORK_BYTES, MAX_SCRAPE_CONCURRENCY,
    MAX_SCRAPE_DEPTH, MAX_SCRAPE_LIMIT, MAX_SCRAPE_SCAN_FILES, MAX_SCRAPE_TASKS, ScrapeError,
    ScrapeItemReport, ScrapeOptions, ScrapeReport, ScrapeService, ScrapeStorageMode,
};
pub use search::{
    CustomScoreRule, HDR_FORMAT_WHITELIST, MAX_CUSTOM_RULES, MAX_FILTER_KEYWORDS,
    MAX_FILTER_LIST_ITEMS, MAX_FILTER_SITE_IDS, MAX_FILTER_SIZE_GB, MAX_KEYWORD_CHARS,
    MAX_RULE_DELTA, MAX_RULE_LABEL_CHARS, MAX_RULE_PATTERN_CHARS, MAX_WEIGHT_ABS, MediaSearchQuery,
    PriorityProfileRules, ProfileRulesError, RESOLUTION_WHITELIST, ResourceFilter, ScoreBreakdown,
    ScoringWeights, SearchContext, SearchDiagnosticCounts, SearchDiagnosticRejection,
    SearchDiagnosticSite, SearchDiagnosticTiming, SearchDiagnosticWarning, SearchDiagnostics,
    SearchEngine, SearchError, SearchLastContext, SearchOutcome, SearchQuery, SearchResultCache,
    SearchSort, SearchSortBy, SearchSourcePage, SearchStream, SearchStreamEvent, SortOrder,
    TorrentCache, TorrentCacheData, TorrentCacheItem, TorrentInfo, TorrentReidentifyData,
    VIDEO_SOURCE_WHITELIST, compare_contexts, dedup_key, filter_and_sort, matches_filter,
    normalize_title_for_match, parse_hdr_format_list, parse_keyword_list,
    parse_priority_profile_rules, parse_resolution_list, parse_video_source_list, score_context,
    score_context_with_rules, score_context_with_weights, sort_results,
};
pub use subscribe::{
    DEFAULT_SCHEDULER_BATCH, DEFAULT_SCHEDULER_CONCURRENCY, DEFAULT_SCHEDULER_TICK,
    MAX_CONSECUTIVE_FAILURES, SubscribeError, SubscriptionCheckResult, SubscriptionScheduler,
    SubscriptionService,
};
pub use transfer::{
    MAX_TRANSFER_CONCURRENCY, MEDIA_EXTENSIONS, TransferError, TransferService, is_media_file_name,
    is_temporary_name,
};
pub use watcher::{
    DEFAULT_DEBOUNCE, DirectoryWatcher, MAX_PENDING_PATHS, MAX_SCAN_FILES, MAX_WATCH_QUEUE,
    ScanResult, WatcherError,
};
