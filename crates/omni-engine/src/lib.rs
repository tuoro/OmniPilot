//! OmniPilot 业务引擎。
//!
//! 提供站点搜索子系统 [`search`]：标题/媒体资源搜索的流式编排、确定性评分、
//! 去重、最近搜索上下文缓存与站点种子缓存。

pub mod download;
pub mod search;

pub use download::{
    DownloadError, DownloadListResult, DownloadService, DownloadSubmission, DownloaderTestResult,
    DownloaderWarning, LiveDownload, LiveDownloadQuery, MAX_LIVE_DOWNLOADERS, MAX_LIVE_ITEMS,
    SubmitDownloadInput, UpdateDownloadInput,
};
pub use search::{
    MediaSearchQuery, ScoreBreakdown, SearchContext, SearchDiagnosticCounts,
    SearchDiagnosticRejection, SearchDiagnosticSite, SearchDiagnosticTiming,
    SearchDiagnosticWarning, SearchDiagnostics, SearchEngine, SearchError, SearchLastContext,
    SearchOutcome, SearchQuery, SearchResultCache, SearchSourcePage, SearchStream,
    SearchStreamEvent, TorrentCache, TorrentCacheData, TorrentCacheItem, TorrentInfo,
    TorrentReidentifyData, dedup_key, normalize_title_for_match, score_context,
};
