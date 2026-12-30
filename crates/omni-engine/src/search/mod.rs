//! 站点搜索子系统。
//!
//! 模块划分：
//! - [`types`]：搜索结果、诊断与流事件的公开数据模型；
//! - [`scorer`]：确定性资源评分（分辨率/来源/HDR/语言/促销/健康度/站点优先级）；
//! - [`dedup`]：基于 infohash / 规范化种子链接 / 标题回退键的跨站去重；
//! - [`cache`]：最近搜索上下文缓存与站点种子缓存；
//! - [`engine`]：流式搜索编排（有界并发、站点隔离、可取消）。

mod cache;
mod classify;
mod dedup;
mod engine;
mod profile;
mod scorer;
mod types;

pub use cache::{
    SearchLastContext, SearchResultCache, TorrentCache, TorrentCacheData, TorrentCacheItem,
    TorrentReidentifyData,
};
pub use dedup::{dedup_key, normalize_title_for_match};
pub use engine::{SearchEngine, SearchError, SearchStream};
pub use profile::{
    CustomScoreRule, HDR_FORMAT_WHITELIST, MAX_CUSTOM_RULES, MAX_FILTER_KEYWORDS,
    MAX_FILTER_LIST_ITEMS, MAX_FILTER_SITE_IDS, MAX_FILTER_SIZE_GB, MAX_KEYWORD_CHARS,
    MAX_RULE_DELTA, MAX_RULE_LABEL_CHARS, MAX_RULE_PATTERN_CHARS, MAX_WEIGHT_ABS,
    PriorityProfileRules, ProfileRulesError, RESOLUTION_WHITELIST, ResourceFilter, ScoringWeights,
    SearchSort, SearchSortBy, SortOrder, VIDEO_SOURCE_WHITELIST, compare_contexts, filter_and_sort,
    matches_filter, parse_hdr_format_list, parse_keyword_list, parse_priority_profile_rules,
    parse_resolution_list, parse_video_source_list, sort_results,
};
pub use scorer::{score_context, score_context_with_rules, score_context_with_weights};
pub use types::{
    MediaSearchQuery, ScoreBreakdown, SearchContext, SearchDiagnosticCounts,
    SearchDiagnosticRejection, SearchDiagnosticSite, SearchDiagnosticTiming,
    SearchDiagnosticWarning, SearchDiagnostics, SearchOutcome, SearchQuery, SearchSourcePage,
    SearchStreamEvent, TorrentInfo,
};
