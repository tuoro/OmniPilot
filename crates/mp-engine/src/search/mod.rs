//! 站点搜索子系统。
//!
//! 模块划分：
//! - [`types`]：搜索结果、诊断与流事件的公开数据模型；
//! - [`scorer`]：确定性资源评分（分辨率/来源/HDR/语言/促销/健康度/站点优先级）；
//! - [`dedup`]：基于 infohash / 规范化种子链接 / 标题回退键的跨站去重；
//! - [`cache`]：最近搜索上下文缓存与站点种子缓存；
//! - [`engine`]：流式搜索编排（有界并发、站点隔离、可取消）。

mod cache;
mod dedup;
mod engine;
mod scorer;
mod types;

pub use cache::{
    SearchLastContext, SearchResultCache, TorrentCache, TorrentCacheData, TorrentCacheItem,
    TorrentReidentifyData,
};
pub use dedup::{dedup_key, normalize_title_for_match};
pub use engine::{SearchEngine, SearchError, SearchStream};
pub use scorer::score_context;
pub use types::{
    MediaSearchQuery, ScoreBreakdown, SearchContext, SearchDiagnosticCounts,
    SearchDiagnosticRejection, SearchDiagnosticSite, SearchDiagnosticTiming,
    SearchDiagnosticWarning, SearchDiagnostics, SearchOutcome, SearchQuery, SearchSourcePage,
    SearchStreamEvent, TorrentInfo,
};
