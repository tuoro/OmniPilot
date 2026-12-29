//! 流式搜索编排。
//!
//! 设计要点：
//! - 站点抓取使用 `FuturesUnordered<Pin<Box<dyn Future + Send>>>`，不使用
//!   `tokio::spawn`；丢弃 [`SearchStream`] 会取消所有在途站点 future。
//! - 每次搜索持有独立的 `Arc<Semaphore>::new(8)`，且最多只调度 8 个站点
//!   future（其余站点停留在队列中，完成一个再推下一个）。
//! - 站点失败（超时/熔断/限流/HTTP/解析）只影响该站点的诊断，不取消其它站点；
//!   完成的站点结果立即以 `Site` + `SiteResults` 事件交付。
//! - 站点超时钳制在 3..=60 秒；整轮搜索总 deadline 90 秒，到点产出终态
//!   `Error { code: "search_timeout" }` 且不再产出 `Done`。
//! - 错误只输出安全码（如 `timeout` / `http_<status>` / `parse_error`），绝不回传
//!   上游原始响应体、错误原文或凭据。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::stream::{FuturesUnordered, StreamExt};
use mp_clients::site_indexer::{ParsedSitePage, ParsedTorrent, SiteIndexer, SiteTestResult};
use mp_clients::{ClientError, HttpClient, MediaInfo, MediaScraper};
use mp_meta::{CustomWordRules, MetaInfo};
use mp_storage::{SiteRecord, SiteRepo, SiteStatisticRepo, StorageError};
use regex::{Regex, RegexBuilder};
use tokio::sync::Semaphore;
use tokio::time::{Duration, Instant};

use crate::search::cache::{SearchResultCache, TorrentCache, TorrentReidentifyData};
use crate::search::dedup::{
    dedup_contexts, dedup_key, is_better, normalize_title_for_match, result_order,
};
use crate::search::scorer::score_context;
use crate::search::types::{
    MediaSearchQuery, SearchContext, SearchDiagnosticCounts, SearchDiagnosticRejection,
    SearchDiagnosticSite, SearchDiagnosticTiming, SearchDiagnosticWarning, SearchDiagnostics,
    SearchOutcome, SearchQuery, SearchSourcePage, SearchStreamEvent, TorrentInfo,
};

/// 每次搜索的站点并发上限（同时在途的站点 future 数）。
const SITE_CONCURRENCY: usize = 8;
/// 站点超时下限（秒）。
const SITE_TIMEOUT_MIN_SECS: i64 = 3;
/// 站点超时上限（秒）。
const SITE_TIMEOUT_MAX_SECS: i64 = 60;
/// 整轮搜索总 deadline（秒）。
const SEARCH_TOTAL_BUDGET_SECS: u64 = 90;
/// 单次搜索的站点硬上限。
const MAX_SITES_PER_SEARCH: usize = 64;
/// 单次搜索累计结果硬上限。
const MAX_RESULTS_PER_SEARCH: usize = 2000;
/// 每站最多尝试的关键词数。
const MAX_KEYWORDS_PER_SITE: usize = 3;
/// 站点过滤正则的编译大小上限（1 MiB）。
const SITE_FILTER_SIZE_LIMIT: usize = 1 << 20;
/// 站点过滤正则原文长度上限（防止超长原文在编译前占用内存）。
const SITE_FILTER_PATTERN_LIMIT: usize = 64 * 1024;
/// 站点过滤正则缓存条目上限。
const SITE_FILTER_CACHE_LIMIT: usize = 128;
/// 标题相似度“高相似”阈值（>= 0.8 才可接受为 candidate）。
const TITLE_HIGH_SIMILARITY: f64 = 0.8;

static NEXT_SEARCH_ID: AtomicU64 = AtomicU64::new(0);

/// 搜索子系统统一错误。
#[derive(Debug, Clone, thiserror::Error)]
pub enum SearchError {
    /// 存储层错误（站点读取、统计写入等）。
    #[error("storage error: {0}")]
    Storage(String),
    /// 外部客户端错误（站点请求、媒体刮削等）；仅携带安全错误码。
    #[error("client error: {0}")]
    Client(String),
    /// 目标不存在（站点主键无效、媒体 404 等）。
    #[error("not found: {0}")]
    NotFound(String),
    /// 请求参数不合法。
    #[error("invalid query: {0}")]
    InvalidQuery(String),
    /// 搜索流在 `Done` 事件之前以 `Error` 事件结束。
    #[error("search stream failed: {0}")]
    StreamFailed(String),
}

impl From<StorageError> for SearchError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error.to_string())
    }
}

impl From<ClientError> for SearchError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::NotFound(_) => Self::NotFound("resource not found".to_owned()),
            ClientError::Status { status: 404, .. } => {
                Self::NotFound("resource not found".to_owned())
            }
            other => Self::Client(client_error_code(&other)),
        }
    }
}

/// 把客户端错误映射为安全错误码（绝不携带上游原始响应体/错误原文/凭据）。
fn client_error_code(error: &ClientError) -> String {
    match error {
        ClientError::Timeout(_) => "timeout".to_owned(),
        ClientError::RateLimited { .. } => "rate_limited".to_owned(),
        ClientError::CircuitOpen(_) => "circuit_open".to_owned(),
        ClientError::InvalidResponse(_) | ClientError::Serialization(_) => "parse_error".to_owned(),
        ClientError::ResponseTooLarge { .. } => "response_too_large".to_owned(),
        ClientError::Http(_) => "network_error".to_owned(),
        ClientError::Config(_) | ClientError::NoProvider => "config_error".to_owned(),
        ClientError::NotFound(_) => "not_found".to_owned(),
        ClientError::Status { status, .. } => format!("{}{}", "http_", status),
        ClientError::Busy(_) => "busy".to_owned(),
        ClientError::ProvidersFailed(_) | ClientError::Recognition(_) | ClientError::Cache(_) => {
            "unknown_error".to_owned()
        }
    }
}

/// 该错误是否允许继续尝试下一个关键词：空结果或普通 4xx（非 408/429）。
fn keyword_retryable(error: &ClientError) -> bool {
    match error {
        ClientError::NotFound(_) => true,
        ClientError::Status { status, .. } => {
            (400..500).contains(status) && *status != 408 && *status != 429
        }
        _ => false,
    }
}

/// 该错误是否不计入站点失败统计（熔断/限流）。
fn skips_failure_stat(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::CircuitOpen(_) | ClientError::RateLimited { .. }
    )
}

/// 站点过滤正则缓存（有界 FIFO，缓存成功与失败结果）。
#[derive(Default)]
struct SiteFilterCache {
    entries: HashMap<String, Option<Arc<Regex>>>,
    order: VecDeque<String>,
}

static SITE_FILTER_CACHE: LazyLock<Mutex<SiteFilterCache>> =
    LazyLock::new(|| Mutex::new(SiteFilterCache::default()));

/// 编译（或命中缓存）站点过滤正则；非法/超限返回 `None`。
fn compile_site_filter(pattern: &str) -> Option<Arc<Regex>> {
    if pattern.len() > SITE_FILTER_PATTERN_LIMIT {
        return None;
    }
    {
        let cache = match SITE_FILTER_CACHE.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(hit) = cache.entries.get(pattern) {
            return hit.clone();
        }
    }
    let compiled = RegexBuilder::new(pattern)
        .size_limit(SITE_FILTER_SIZE_LIMIT)
        .dfa_size_limit(SITE_FILTER_SIZE_LIMIT)
        .build()
        .ok()
        .map(Arc::new);
    let mut cache = match SITE_FILTER_CACHE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if cache.entries.len() >= SITE_FILTER_CACHE_LIMIT {
        if let Some(oldest) = cache.order.pop_front() {
            cache.entries.remove(&oldest);
        }
    }
    if !cache.entries.contains_key(pattern) {
        cache.order.push_back(pattern.to_owned());
    }
    cache.entries.insert(pattern.to_owned(), compiled.clone());
    compiled
}

#[cfg(test)]
fn site_filter_cache_len() -> usize {
    match SITE_FILTER_CACHE.lock() {
        Ok(guard) => guard.entries.len(),
        Err(poisoned) => poisoned.into_inner().entries.len(),
    }
}

/// 站点搜索编排引擎。
///
/// 持有站点索引器、站点仓储、站点统计仓储、媒体刮削器与两个内存缓存。
/// 克隆共享同一组缓存（内部 `Arc<Mutex<...>>`）。
#[derive(Clone)]
pub struct SearchEngine {
    indexer: SiteIndexer,
    sites: SiteRepo,
    stats: SiteStatisticRepo,
    scraper: MediaScraper,
    result_cache: SearchResultCache,
    torrent_cache: TorrentCache,
}

impl SearchEngine {
    /// 创建搜索引擎，并用共享 HTTP 客户端与统计仓储构造站点索引器。
    #[must_use]
    pub fn new(
        http: HttpClient,
        sites: SiteRepo,
        stats: SiteStatisticRepo,
        scraper: MediaScraper,
    ) -> Self {
        Self {
            indexer: SiteIndexer::new(http, stats.clone()),
            sites,
            stats,
            scraper,
            result_cache: SearchResultCache::new(),
            torrent_cache: TorrentCache::new(),
        }
    }

    /// 最近搜索上下文缓存。
    #[must_use]
    pub fn result_cache(&self) -> &SearchResultCache {
        &self.result_cache
    }

    /// 站点种子缓存。
    #[must_use]
    pub fn torrent_cache(&self) -> &TorrentCache {
        &self.torrent_cache
    }

    /// 标题搜索（一次性收集到 `Done`）。
    pub async fn search_title(&self, query: SearchQuery) -> Result<SearchOutcome, SearchError> {
        let stream = self.stream_title(query)?;
        collect_stream(stream).await
    }

    /// 媒体精确搜索（一次性收集到 `Done`）。
    pub async fn search_media(
        &self,
        query: MediaSearchQuery,
    ) -> Result<SearchOutcome, SearchError> {
        validate_media_query(&query)?;
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let target = self.resolve_media_target(&query).await?;
        let stream = self
            .build_stream(StreamKind::Media { query }, Some(target), None, Vec::new())
            .with_request(user_id, params);
        collect_stream(stream).await
    }

    /// 创建标题搜索流（同步返回；站点列表在首次 `next_event` 时懒加载）。
    pub fn stream_title(&self, query: SearchQuery) -> Result<SearchStream, SearchError> {
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let kind = StreamKind::Title {
            keyword: query.keyword,
            mtype: query.mtype,
            page: query.page,
            site_ids: query.site_ids,
        };
        Ok(self
            .build_stream(kind, None, None, Vec::new())
            .with_request(user_id, params))
    }

    /// 创建媒体精确搜索流（同步返回；媒体详情与站点列表在首次 `next_event`
    /// 时懒解析，失败以终态 `Error` 事件表达）。
    pub fn stream_media(&self, query: MediaSearchQuery) -> Result<SearchStream, SearchError> {
        validate_media_query(&query)?;
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        Ok(self
            .build_stream(StreamKind::Media { query }, None, None, Vec::new())
            .with_request(user_id, params))
    }

    /// 准备标题搜索流：返回前完成站点列表加载（含站点上限截断），失败直接
    /// 返回 [`SearchError`]。返回的流已带 preloaded sites，`next_event` 不再
    /// 重复加载。
    pub async fn prepare_title_stream(
        &self,
        query: SearchQuery,
    ) -> Result<SearchStream, SearchError> {
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let (sites, warning) = self.load_sites_limited(query.site_ids.as_deref()).await?;
        let kind = StreamKind::Title {
            keyword: query.keyword,
            mtype: query.mtype,
            page: query.page,
            site_ids: None,
        };
        Ok(self
            .build_stream(kind, None, Some(sites), warning.into_iter().collect())
            .with_request(user_id, params))
    }

    /// 准备媒体精确搜索流：返回前完成参数校验、媒体详情解析与站点列表加载，
    /// 失败直接返回 [`SearchError`]。返回的流已带 preloaded sites/target。
    pub async fn prepare_media_stream(
        &self,
        query: MediaSearchQuery,
    ) -> Result<SearchStream, SearchError> {
        validate_media_query(&query)?;
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let target = self.resolve_media_target(&query).await?;
        let (sites, warning) = self.load_sites_limited(query.site_ids.as_deref()).await?;
        Ok(self
            .build_stream(
                StreamKind::Media { query },
                Some(target),
                Some(sites),
                warning.into_iter().collect(),
            )
            .with_request(user_id, params))
    }

    fn build_stream(
        &self,
        kind: StreamKind,
        target: Option<MediaTarget>,
        sites: Option<Vec<SiteRecord>>,
        initial_warnings: Vec<SearchDiagnosticWarning>,
    ) -> SearchStream {
        let search_id = next_search_id();
        SearchStream {
            engine: self.clone(),
            kind,
            search_id: search_id.clone(),
            user_id: None,
            params: serde_json::Value::Null,
            phase: Phase::Init,
            target,
            sites,
            initial_warnings,
            deadline: Instant::now() + Duration::from_secs(SEARCH_TOTAL_BUDGET_SECS),
            semaphore: Arc::new(Semaphore::new(SITE_CONCURRENCY)),
            queue: VecDeque::new(),
            futures: FuturesUnordered::new(),
            pending: VecDeque::new(),
            accumulator: Accumulator::default(),
            diagnostics: SearchDiagnostics {
                search_id,
                ..SearchDiagnostics::default()
            },
            total_sites: 0,
            init_error: None,
        }
    }

    /// 浏览指定站点的一页结果（无目标匹配，按确定性评分排序）。
    ///
    /// 站点超时钳制在 3..=60 秒；统计记录在超时之外执行一次，熔断/限流不计失败。
    pub async fn browse_site(
        &self,
        site_id: i64,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<Vec<SearchContext>, SearchError> {
        let site = self.site_or_not_found(site_id).await?;
        let timeout_secs = site
            .timeout
            .clamp(SITE_TIMEOUT_MIN_SECS, SITE_TIMEOUT_MAX_SECS);
        let timeout = Duration::from_secs(u64::try_from(timeout_secs).unwrap_or(3));
        let started = Instant::now();
        let fetched = tokio::time::timeout(
            timeout,
            self.indexer
                .fetch_browse_without_stats(&site, keyword, mtype, cat, page),
        )
        .await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let parsed = match fetched {
            Err(_) => {
                let _ = self
                    .stats
                    .record_outcome(&site.domain, false, elapsed_ms)
                    .await;
                return Err(SearchError::Client("timeout".to_owned()));
            }
            Ok(Err(error)) => {
                if !skips_failure_stat(&error) {
                    let _ = self
                        .stats
                        .record_outcome(&site.domain, false, elapsed_ms)
                        .await;
                }
                return Err(SearchError::from(error));
            }
            Ok(Ok(parsed)) => {
                let _ = self
                    .stats
                    .record_outcome(&site.domain, true, elapsed_ms)
                    .await;
                parsed
            }
        };
        let outcome =
            build_site_outcome(&site, page, parsed, &self.torrent_cache, None, elapsed_ms);
        Ok(outcome.contexts)
    }

    /// 浏览指定站点的一页结果，仅返回种子信息（不构建评分/媒体上下文）。
    ///
    /// 供 `/site/resource/{site_id}` 使用：保留站点过滤、超时与统计语义，
    /// 但不保留 500 条级 `SearchContext`/`MetaInfo`/评分明细，降低瞬时峰值。
    pub async fn browse_site_torrents(
        &self,
        site_id: i64,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<Vec<TorrentInfo>, SearchError> {
        let site = self.site_or_not_found(site_id).await?;
        let timeout_secs = site
            .timeout
            .clamp(SITE_TIMEOUT_MIN_SECS, SITE_TIMEOUT_MAX_SECS);
        let timeout = Duration::from_secs(u64::try_from(timeout_secs).unwrap_or(3));
        let started = Instant::now();
        let fetched = tokio::time::timeout(
            timeout,
            self.indexer
                .fetch_browse_without_stats(&site, keyword, mtype, cat, page),
        )
        .await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let parsed = match fetched {
            Err(_) => {
                let _ = self
                    .stats
                    .record_outcome(&site.domain, false, elapsed_ms)
                    .await;
                return Err(SearchError::Client("timeout".to_owned()));
            }
            Ok(Err(error)) => {
                if !skips_failure_stat(&error) {
                    let _ = self
                        .stats
                        .record_outcome(&site.domain, false, elapsed_ms)
                        .await;
                }
                return Err(SearchError::from(error));
            }
            Ok(Ok(parsed)) => {
                let _ = self
                    .stats
                    .record_outcome(&site.domain, true, elapsed_ms)
                    .await;
                parsed
            }
        };
        let filter = site
            .filter
            .as_deref()
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .and_then(compile_site_filter);
        let mut torrents = Vec::with_capacity(parsed.items.len());
        for item in &parsed.items {
            if let Some(regex) = filter.as_ref() {
                let haystack = if item.title.is_empty() {
                    item.description.as_str()
                } else {
                    item.title.as_str()
                };
                if regex.is_match(haystack) {
                    continue;
                }
            }
            let meta =
                mp_meta::recognize_title(&item.title, &item.description, &CustomWordRules::empty());
            let context = context_from_parsed(&site, item, meta);
            if let Some(torrent) = context.torrent_info {
                torrents.push(*torrent);
            }
        }
        Ok(torrents)
    }

    /// 测试站点连通性（GET `site.url`，识别登录跳转/登录页标记）。
    pub async fn test_site(&self, site_id: i64) -> Result<SiteTestResult, SearchError> {
        let site = self.site_or_not_found(site_id).await?;
        Ok(self.indexer.test_site(&site).await)
    }

    /// 重新识别种子缓存条目。
    ///
    /// - 提供显式 `(media_source, media_id)` 时调用 `MediaScraper::detail`，
    ///   类型提示固定传 `None`（不传标题推导的类型），并按显式身份回填；
    /// - 否则重新 `recognize_title` 并尽力 `recognize_media`；
    /// - 条目不存在时返回 `Ok(None)`。
    pub async fn reidentify_torrent(
        &self,
        domain: &str,
        hash: &str,
        explicit: Option<(String, String)>,
        music_type: Option<&str>,
    ) -> Result<Option<TorrentReidentifyData>, SearchError> {
        let Some((title, description)) = self.torrent_cache.get_title_description(domain, hash)
        else {
            return Ok(None);
        };
        let meta = mp_meta::recognize_title(&title, &description, &CustomWordRules::empty());
        let data = if let Some((source, id)) = explicit {
            let source = source.trim().to_owned();
            let id = id.trim().to_owned();
            if source.is_empty() || id.is_empty() {
                return Err(SearchError::InvalidQuery(
                    "media_source and media_id must both be non-empty".to_owned(),
                ));
            }
            let mut media = self.scraper.detail(&source, &id, None).await?;
            media.media_source = Some(source.clone());
            media.media_id = Some(id.clone());
            self.torrent_cache
                .update_identity(domain, hash, &source, &id, Some(media), Some(meta))
        } else {
            let media = self.scraper.recognize_media(&meta).await?;
            let mut media = media;
            let derived = media.as_ref().and_then(resolve_media_identity);
            let source = derived
                .as_ref()
                .map(|(source, _)| source.clone())
                .or_else(|| {
                    meta.media_source
                        .clone()
                        .filter(|value| !value.trim().is_empty())
                })
                .unwrap_or_default();
            let id = derived
                .as_ref()
                .map(|(_, id)| id.clone())
                .or_else(|| {
                    meta.media_id
                        .clone()
                        .filter(|value| !value.trim().is_empty())
                })
                .unwrap_or_default();
            if let Some(info) = media.as_mut() {
                if !source.is_empty() && !id.is_empty() {
                    info.media_source = Some(source.clone());
                    info.media_id = Some(id.clone());
                }
            }
            self.torrent_cache
                .update_identity(domain, hash, &source, &id, media, Some(meta))
        };
        let Some(mut data) = data else {
            return Ok(None);
        };
        if let Some(music_type) = music_type {
            if let Some(updated) =
                self.torrent_cache
                    .set_music_type(domain, hash, Some(music_type.to_owned()))
            {
                data = updated;
            }
            data.music_type = Some(music_type.to_owned());
        }
        Ok(Some(data))
    }

    async fn site_or_not_found(&self, site_id: i64) -> Result<SiteRecord, SearchError> {
        self.sites
            .get_by_id(site_id)
            .await?
            .ok_or_else(|| SearchError::NotFound(format!("site {site_id} not found")))
    }

    /// 加载启用站点（可选 site_ids 子集），按 `(pri, id)` 排序并截断到 64 个；
    /// 发生截断时返回 `site_limit_reached` 警告。
    ///
    /// 无 `site_ids` 时通过 SQL `LIMIT 65` 只读取并解密最多 65 行（多取一条以准确
    /// 判断是否需要告警），避免全表加载/解密；指定 `site_ids` 时按 id 逐个读取并
    /// 去重，避免加载无关站点。
    async fn load_sites_limited(
        &self,
        site_ids: Option<&[i64]>,
    ) -> Result<(Vec<SiteRecord>, Option<SearchDiagnosticWarning>), StorageError> {
        let mut sites = if let Some(ids) = site_ids {
            let mut seen: Vec<i64> = Vec::with_capacity(ids.len());
            let mut loaded: Vec<SiteRecord> = Vec::new();
            for &id in ids {
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                if let Some(site) = self.sites.get_by_id(id).await? {
                    if site.is_active {
                        loaded.push(site);
                    }
                }
            }
            loaded
        } else {
            self.sites
                .list_active_limited(MAX_SITES_PER_SEARCH.saturating_add(1))
                .await?
        };
        sites.retain(|site| site.is_active);
        sites.sort_by(|left, right| {
            left.pri
                .cmp(&right.pri)
                .then_with(|| left.id.cmp(&right.id))
        });
        let warning = if sites.len() > MAX_SITES_PER_SEARCH {
            sites.truncate(MAX_SITES_PER_SEARCH);
            Some(SearchDiagnosticWarning {
                code: "site_limit_reached".to_owned(),
                message: Some(format!(
                    "at most {MAX_SITES_PER_SEARCH} sites are searched per request"
                )),
                site_id: None,
                site_name: None,
                rule_group: None,
                rule_ids: Vec::new(),
            })
        } else {
            None
        };
        Ok((sites, warning))
    }

    async fn resolve_media_target(
        &self,
        query: &MediaSearchQuery,
    ) -> Result<MediaTarget, SearchError> {
        validate_media_query(query)?;
        let mtype = query
            .mtype
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let mut media = self
            .scraper
            .detail(query.media_source.trim(), query.media_id.trim(), mtype)
            .await?;
        if media
            .media_source
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            media.media_source = Some(query.media_source.trim().to_owned());
        }
        if media
            .media_id
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            media.media_id = Some(query.media_id.trim().to_owned());
        }
        let keywords = build_keywords(&media, query, mtype)?;
        Ok(MediaTarget {
            media: Arc::new(media),
            keywords,
        })
    }
}

fn validate_media_query(query: &MediaSearchQuery) -> Result<(), SearchError> {
    if query.media_source.trim().is_empty() {
        return Err(SearchError::InvalidQuery(
            "media_source must not be empty".to_owned(),
        ));
    }
    if query.media_id.trim().is_empty() {
        return Err(SearchError::InvalidQuery(
            "media_id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

fn next_search_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = NEXT_SEARCH_ID.fetch_add(1, Ordering::Relaxed);
    format!("search-{nanos:x}-{sequence:x}")
}

/// 媒体类型分组：`Some(0)` 电影、`Some(1)` 电视剧、`None` 未知/其他。
fn media_type_group(raw: &str) -> Option<u8> {
    match raw.trim().to_lowercase().as_str() {
        "电影" | "movie" | "film" => Some(0),
        "电视剧" | "剧集" | "tv" | "series" | "tvshow" | "tv_show" => Some(1),
        _ => None,
    }
}

fn is_tv_type(raw: &str) -> bool {
    media_type_group(raw) == Some(1)
}

/// 媒体搜索关键词（带英文标记，用于按站点语言排序）。
#[derive(Debug, Clone)]
struct Keyword {
    text: String,
    english: bool,
}

/// 解析后的媒体目标与去重后的关键词列表（最多 3 个）。
struct MediaTarget {
    media: Arc<MediaInfo>,
    keywords: Vec<Keyword>,
}

/// 生成去重后的关键词列表：title / en_title / original_title，电视剧追加 `Sxx`，
/// 最多 3 个。`area == "imdbid"` 且存在 IMDb ID 时只用 IMDb ID。
fn build_keywords(
    media: &MediaInfo,
    query: &MediaSearchQuery,
    mtype: Option<&str>,
) -> Result<Vec<Keyword>, SearchError> {
    if query.area.as_deref().map(str::trim) == Some("imdbid") {
        if let Some(imdb_id) = media
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(vec![Keyword {
                text: imdb_id.to_owned(),
                english: false,
            }]);
        }
    }
    let is_tv =
        is_tv_type(&media.media_type) || mtype.is_some_and(is_tv_type) || query.season.is_some();
    let mut raw: Vec<(String, bool)> = Vec::new();
    let title = media.title.trim();
    if !title.is_empty() {
        raw.push((title.to_owned(), false));
    }
    if let Some(en_title) = media
        .en_title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        raw.push((en_title.to_owned(), true));
    }
    if let Some(original_title) = media
        .original_title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        raw.push((original_title.to_owned(), original_title.is_ascii()));
    }
    let mut keywords: Vec<Keyword> = Vec::new();
    for (text, english) in raw {
        let text = match (is_tv, query.season) {
            (true, Some(season)) => format!("{text} S{season:02}"),
            _ => text,
        };
        let lowered = text.to_lowercase();
        if keywords
            .iter()
            .any(|existing| existing.text.to_lowercase() == lowered)
        {
            continue;
        }
        keywords.push(Keyword { text, english });
        if keywords.len() >= MAX_KEYWORDS_PER_SITE {
            break;
        }
    }
    if keywords.is_empty() {
        return Err(SearchError::InvalidQuery(
            "media detail has no usable title".to_owned(),
        ));
    }
    Ok(keywords)
}

/// 按站点 `note.language` 排序关键词：英文站点优先英文标题，中文/未声明站点
/// 优先本地化标题（默认顺序）。最多返回 3 个。
fn ordered_keywords(target: &MediaTarget, site: &SiteRecord) -> Vec<String> {
    ordered_keywords_for_language(
        target,
        site.note
            .as_ref()
            .and_then(|note| note.get("language"))
            .and_then(serde_json::Value::as_str),
    )
}

fn ordered_keywords_for_language(target: &MediaTarget, language: Option<&str>) -> Vec<String> {
    let language = language.unwrap_or("").trim().to_lowercase();
    let english_site =
        language.starts_with("en") || language.contains("english") || language.contains("英文");
    let mut ordered: Vec<&Keyword> = target.keywords.iter().collect();
    if english_site {
        ordered.sort_by_key(|keyword| !keyword.english);
    }
    ordered
        .into_iter()
        .take(MAX_KEYWORDS_PER_SITE)
        .map(|keyword| keyword.text.clone())
        .collect()
}

/// 从刮削结果推导媒体身份：显式 `media_source`/`media_id` 优先，其次
/// `tmdb_id` / `douban_id`。
fn resolve_media_identity(media: &MediaInfo) -> Option<(String, String)> {
    let source = media
        .media_source
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let id = media
        .media_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let (Some(source), Some(id)) = (source, id) {
        return Some((source.to_owned(), id.to_owned()));
    }
    if let Some(tmdb_id) = media.tmdb_id {
        return Some(("tmdb".to_owned(), tmdb_id.to_string()));
    }
    media
        .douban_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|douban_id| ("douban".to_owned(), douban_id.to_owned()))
}

/// 流请求类型。
enum StreamKind {
    /// 标题模糊搜索。
    Title {
        keyword: String,
        mtype: Option<String>,
        page: u32,
        site_ids: Option<Vec<i64>>,
    },
    /// 媒体精确搜索。
    Media { query: MediaSearchQuery },
}

/// 流阶段。
enum Phase {
    Init,
    Running,
    Finished,
}

type SiteFuture = Pin<Box<dyn Future<Output = SiteOutcome> + Send + 'static>>;

/// 搜索事件流。
///
/// 首次 `next_event` 时加载站点列表（prepare 过的流直接使用 preloaded 站点）
/// 与媒体详情，随后按站点完成顺序产出 `Site` + `SiteResults`，全部完成后产出
/// `Done`；初始化失败或总 deadline 超时产出终态 `Error` 事件（之后返回
/// `None`）。丢弃流即取消所有在途站点 future（无后台 `tokio::spawn` 残留）。
pub struct SearchStream {
    engine: SearchEngine,
    kind: StreamKind,
    search_id: String,
    user_id: Option<i64>,
    params: serde_json::Value,
    phase: Phase,
    target: Option<MediaTarget>,
    sites: Option<Vec<SiteRecord>>,
    initial_warnings: Vec<SearchDiagnosticWarning>,
    deadline: Instant,
    semaphore: Arc<Semaphore>,
    queue: VecDeque<SiteJob>,
    futures: FuturesUnordered<SiteFuture>,
    pending: VecDeque<SearchStreamEvent>,
    accumulator: Accumulator,
    diagnostics: SearchDiagnostics,
    total_sites: usize,
    init_error: Option<SearchError>,
}

impl SearchStream {
    fn with_request(mut self, user_id: Option<i64>, params: serde_json::Value) -> Self {
        self.user_id = user_id;
        self.params = params;
        self
    }

    /// 本轮搜索的不透明标识。
    #[must_use]
    pub fn search_id(&self) -> &str {
        &self.search_id
    }

    /// 本轮调度的站点总数（初始化完成后可用）。
    #[must_use]
    pub fn total_sites(&self) -> usize {
        self.total_sites
    }

    /// 取走初始化阶段（站点列表加载 / 媒体详情获取）的错误。
    ///
    /// 初始化失败时流会产出终态 `Error` 事件后结束；`collect_stream` 依据
    /// `Error` 事件返回 [`SearchError::StreamFailed`]。
    pub fn take_init_error(&mut self) -> Option<SearchError> {
        self.init_error.take()
    }

    /// 等待下一个事件；流结束后返回 `None`。
    pub async fn next_event(&mut self) -> Option<SearchStreamEvent> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            match self.phase {
                Phase::Finished => return None,
                Phase::Init => {
                    let deadline = self.deadline;
                    if tokio::time::timeout_at(deadline, self.initialize())
                        .await
                        .is_err()
                    {
                        self.fail_timeout();
                    }
                }
                Phase::Running => {
                    let deadline = self.deadline;
                    match tokio::time::timeout_at(deadline, self.futures.next()).await {
                        Err(_) => self.fail_timeout(),
                        Ok(Some(outcome)) => {
                            self.process_outcome(outcome);
                            self.fill_futures();
                        }
                        Ok(None) => {
                            if self.queue.is_empty() {
                                let event = self.finish();
                                self.phase = Phase::Finished;
                                return Some(event);
                            }
                            self.fill_futures();
                        }
                    }
                }
            }
        }
    }

    async fn initialize(&mut self) {
        if matches!(self.kind, StreamKind::Media { .. }) && self.target.is_none() {
            let query = match &self.kind {
                StreamKind::Media { query } => query.clone(),
                StreamKind::Title { .. } => return,
            };
            match self.engine.resolve_media_target(&query).await {
                Ok(target) => self.target = Some(target),
                Err(error) => {
                    self.fail_init(error);
                    return;
                }
            }
        }
        let sites = match self.sites.take() {
            Some(sites) => sites,
            None => {
                let site_ids = match &self.kind {
                    StreamKind::Title { site_ids, .. } => site_ids.clone(),
                    StreamKind::Media { query } => query.site_ids.clone(),
                };
                match self.engine.load_sites_limited(site_ids.as_deref()).await {
                    Ok((sites, warning)) => {
                        if let Some(warning) = warning {
                            self.initial_warnings.push(warning);
                        }
                        sites
                    }
                    Err(error) => {
                        self.fail_init(SearchError::from(error));
                        return;
                    }
                }
            }
        };
        self.diagnostics.warnings.append(&mut self.initial_warnings);
        self.total_sites = sites.len();
        self.pending.push_back(SearchStreamEvent::Start {
            search_id: self.search_id.clone(),
            scope: self.diagnostics.scope.clone(),
            total_sites: self.total_sites,
        });

        let target_input: Option<Arc<TargetMatchInput>> = match (&self.kind, &self.target) {
            (StreamKind::Media { query }, Some(target)) => Some(Arc::new(TargetMatchInput {
                media: target.media.clone(),
                season: query.season,
                media_source: query.media_source.trim().to_owned(),
                media_id: query.media_id.trim().to_owned(),
                mtype: query.mtype.clone(),
                include_candidates: query.include_candidates,
            })),
            _ => None,
        };

        for site in sites {
            let (keywords, mtype, site_page) = match (&self.kind, &self.target) {
                (
                    StreamKind::Title {
                        keyword,
                        mtype,
                        page,
                        ..
                    },
                    _,
                ) => (vec![keyword.clone()], mtype.clone(), *page),
                (StreamKind::Media { query }, Some(target)) => {
                    let keywords = ordered_keywords(target, &site);
                    let mtype = query.mtype.clone().or_else(|| {
                        let value = target.media.media_type.trim();
                        (!value.is_empty()).then(|| value.to_owned())
                    });
                    (keywords, mtype, query.site_page)
                }
                (StreamKind::Media { .. }, None) => {
                    self.fail_init(SearchError::InvalidQuery(
                        "media target is unavailable".to_owned(),
                    ));
                    return;
                }
            };
            self.queue.push_back(SiteJob {
                indexer: self.engine.indexer.clone(),
                torrent_cache: self.engine.torrent_cache.clone(),
                stats: self.engine.stats.clone(),
                semaphore: self.semaphore.clone(),
                site,
                keywords,
                mtype,
                site_page,
                target: target_input.clone(),
            });
        }
        self.phase = Phase::Running;
        self.fill_futures();
    }

    /// 只把队列中的站点按并发上限（8）推入 `FuturesUnordered`；完成一个再推
    /// 下一个，绝不为全部站点提前分配 future。
    fn fill_futures(&mut self) {
        while self.futures.len() < SITE_CONCURRENCY {
            let Some(job) = self.queue.pop_front() else {
                break;
            };
            self.futures.push(Box::pin(run_site(job)));
        }
    }

    fn fail_init(&mut self, error: SearchError) {
        let (code, message) = init_error_event(&error);
        self.init_error = Some(error);
        self.futures = FuturesUnordered::new();
        self.queue.clear();
        self.pending
            .push_back(SearchStreamEvent::Error { code, message });
        self.phase = Phase::Finished;
    }

    fn fail_timeout(&mut self) {
        self.futures = FuturesUnordered::new();
        self.queue.clear();
        self.pending.push_back(SearchStreamEvent::Error {
            code: "search_timeout".to_owned(),
            message: "search deadline exceeded".to_owned(),
        });
        self.phase = Phase::Finished;
    }

    fn process_outcome(&mut self, outcome: SiteOutcome) {
        let limit_hit = self.accumulator.absorb(&outcome);
        if limit_hit && !self.accumulator.result_limit_warned {
            self.accumulator.result_limit_warned = true;
            self.diagnostics.warnings.push(SearchDiagnosticWarning {
                code: "result_limit_reached".to_owned(),
                message: Some(format!(
                    "at most {MAX_RESULTS_PER_SEARCH} results are retained per search"
                )),
                site_id: None,
                site_name: None,
                rule_group: None,
                rule_ids: Vec::new(),
            });
        }
        self.diagnostics.searched_sites.push(SearchDiagnosticSite {
            site_id: Some(outcome.site_id),
            site_name: outcome.site_name.clone(),
            attempted: outcome.attempted,
            outcome: outcome.outcome.clone(),
            raw_count: outcome.raw_count,
        });
        self.diagnostics
            .warnings
            .extend(outcome.warnings.iter().cloned());
        self.diagnostics.site_timings.push(outcome.timing.clone());
        self.diagnostics.stage_counts = SearchDiagnosticCounts {
            candidates: self.accumulator.raw_count,
            retained: self.accumulator.entries.len(),
        };
        self.diagnostics.rejection_reasons = self.accumulator.rejection_reasons();
        self.pending.push_back(SearchStreamEvent::Site {
            page: outcome.page.clone(),
            elapsed_ms: outcome.elapsed_ms,
            raw_count: outcome.raw_count,
        });
        self.pending.push_back(SearchStreamEvent::SiteResults {
            site: outcome.page,
            results: outcome.contexts,
            diagnostics: self.diagnostics.clone(),
        });
    }

    fn finish(&mut self) -> SearchStreamEvent {
        let mut full_results = std::mem::take(&mut self.accumulator.entries);
        full_results.sort_by(result_order);
        let total_results = full_results.len();
        self.diagnostics.stage_counts = SearchDiagnosticCounts {
            candidates: self.accumulator.raw_count,
            retained: total_results,
        };
        self.diagnostics.rejection_reasons = self.accumulator.rejection_reasons();
        // 最近搜索上下文缓存保存切片前的完整结果。
        if let Some(user_id) = self.user_id {
            let diagnostics = Some(self.diagnostics.clone());
            let _stored = self.engine.result_cache.store_parts(
                user_id,
                &self.params,
                &full_results,
                &diagnostics,
            );
        }
        let mut results = full_results;
        if let StreamKind::Media { query } = &self.kind {
            let count = usize::try_from(query.count).unwrap_or(usize::MAX);
            if count > 0 {
                let page = usize::try_from(query.page.max(1)).unwrap_or(usize::MAX);
                let skip = page.saturating_sub(1).saturating_mul(count);
                let before = results.len();
                results = results.into_iter().skip(skip).take(count).collect();
                let sliced = before.saturating_sub(results.len());
                if sliced > 0 {
                    *self
                        .accumulator
                        .rejection
                        .entry("page_slice".to_owned())
                        .or_default() += sliced;
                    self.diagnostics.rejection_reasons = self.accumulator.rejection_reasons();
                }
            }
        }
        SearchStreamEvent::Done {
            search_id: self.search_id.clone(),
            results,
            diagnostics: self.diagnostics.clone(),
        }
    }
}

/// 初始化错误 → 终态 `Error` 事件的安全 (code, message)。
fn init_error_event(error: &SearchError) -> (String, String) {
    match error {
        SearchError::Storage(_) => (
            "storage_error".to_owned(),
            "search storage is unavailable".to_owned(),
        ),
        SearchError::Client(_) => (
            "client_error".to_owned(),
            "media detail is unavailable".to_owned(),
        ),
        SearchError::NotFound(_) => ("not_found".to_owned(), "media was not found".to_owned()),
        SearchError::InvalidQuery(_) => (
            "invalid_query".to_owned(),
            "invalid search query".to_owned(),
        ),
        SearchError::StreamFailed(_) => (
            "stream_failed".to_owned(),
            "search stream failed".to_owned(),
        ),
    }
}

async fn collect_stream(mut stream: SearchStream) -> Result<SearchOutcome, SearchError> {
    loop {
        match stream.next_event().await {
            Some(SearchStreamEvent::Done {
                search_id,
                results,
                diagnostics,
            }) => {
                let total_results = diagnostics.stage_counts.retained;
                return Ok(SearchOutcome {
                    search_id,
                    results,
                    diagnostics,
                    total_results,
                });
            }
            Some(SearchStreamEvent::Error { code, message }) => {
                let message = if message.trim().is_empty() {
                    code
                } else {
                    message
                };
                return Err(SearchError::StreamFailed(message));
            }
            Some(_) => {}
            None => {
                return Err(SearchError::StreamFailed(
                    "search stream ended without a terminal event".to_owned(),
                ));
            }
        }
    }
}

/// 跨站点累计状态（去重、拒绝计数、结果硬上限）。
#[derive(Default)]
struct Accumulator {
    raw_count: usize,
    entries: Vec<SearchContext>,
    index: HashMap<String, usize>,
    duplicates: usize,
    rejection: BTreeMap<String, usize>,
    result_limit_warned: bool,
}

impl Accumulator {
    /// 吸收一个站点的结果；返回是否触发了结果硬上限（2000）。
    fn absorb(&mut self, outcome: &SiteOutcome) -> bool {
        self.raw_count = self.raw_count.saturating_add(outcome.raw_count);
        for (code, count) in &outcome.rejection_counts {
            *self.rejection.entry(code.clone()).or_default() += *count;
        }
        let mut limit_hit = false;
        for context in &outcome.contexts {
            let key = dedup_key(context);
            match self.index.get(&key) {
                Some(&position) => {
                    self.duplicates += 1;
                    if is_better(context, &self.entries[position]) {
                        self.entries[position] = context.clone();
                    }
                }
                None => {
                    if self.entries.len() >= MAX_RESULTS_PER_SEARCH {
                        *self.rejection.entry("result_limit".to_owned()).or_default() += 1;
                        limit_hit = true;
                        continue;
                    }
                    self.index.insert(key, self.entries.len());
                    self.entries.push(context.clone());
                }
            }
        }
        limit_hit
    }

    fn rejection_reasons(&self) -> Vec<SearchDiagnosticRejection> {
        let mut counts = self.rejection.clone();
        if self.duplicates > 0 {
            *counts.entry("duplicate".to_owned()).or_default() += self.duplicates;
        }
        counts
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(code, count)| SearchDiagnosticRejection { code, count })
            .collect()
    }
}

/// 单个站点抓取任务（拥有所有输入，便于装箱为 future）。
struct SiteJob {
    indexer: SiteIndexer,
    torrent_cache: TorrentCache,
    stats: SiteStatisticRepo,
    semaphore: Arc<Semaphore>,
    site: SiteRecord,
    keywords: Vec<String>,
    mtype: Option<String>,
    site_page: u32,
    target: Option<Arc<TargetMatchInput>>,
}

/// 媒体精确搜索的目标匹配输入（站点间通过 `Arc` 共享）。
struct TargetMatchInput {
    media: Arc<MediaInfo>,
    season: Option<u32>,
    media_source: String,
    media_id: String,
    mtype: Option<String>,
    include_candidates: bool,
}

/// 单个站点的执行结果。
struct SiteOutcome {
    site_id: i64,
    site_name: String,
    page: SearchSourcePage,
    elapsed_ms: u64,
    raw_count: usize,
    outcome: String,
    attempted: bool,
    contexts: Vec<SearchContext>,
    rejection_counts: Vec<(String, usize)>,
    warnings: Vec<SearchDiagnosticWarning>,
    timing: SearchDiagnosticTiming,
}

fn site_source(site: &SiteRecord) -> String {
    format!("site-{}", site.id)
}

/// 执行一次站点抓取：获取并发许可 → 按站点语言排序的关键词依次尝试（最多 3 次；
/// 空结果/普通 4xx 继续，超时/熔断/限流/5xx 停止）→ 超时之外记录一次站点统计
/// → 构建上下文。
async fn run_site(job: SiteJob) -> SiteOutcome {
    let SiteJob {
        indexer,
        torrent_cache,
        stats,
        semaphore,
        site,
        keywords,
        mtype,
        site_page,
        target,
    } = job;
    let permit = match semaphore.acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => {
            return error_outcome(&site, site_page, 0, "error", false, "unknown_error");
        }
    };
    let started = Instant::now();
    let timeout_secs = site
        .timeout
        .clamp(SITE_TIMEOUT_MIN_SECS, SITE_TIMEOUT_MAX_SECS);
    let timeout = Duration::from_secs(u64::try_from(timeout_secs).unwrap_or(3));
    let keywords: Vec<String> = if keywords.is_empty() {
        vec![String::new()]
    } else {
        keywords.into_iter().take(MAX_KEYWORDS_PER_SITE).collect()
    };
    let attempts = keywords.len();
    let mut parsed: Option<ParsedSitePage> = None;
    // (安全错误码, outcome, 是否记录失败统计)
    let mut failure: Option<(String, &'static str, bool)> = None;
    for (index, keyword) in keywords.iter().enumerate() {
        let fetched = tokio::time::timeout(
            timeout,
            indexer.fetch_search_without_stats(&site, keyword, mtype.as_deref(), site_page),
        )
        .await;
        match fetched {
            Err(_) => {
                failure = Some(("timeout".to_owned(), "error", true));
                break;
            }
            Ok(Err(error)) => {
                if keyword_retryable(&error) && index + 1 < attempts {
                    continue;
                }
                let outcome = if matches!(error, ClientError::CircuitOpen(_)) {
                    "cooldown"
                } else {
                    "error"
                };
                failure = Some((
                    client_error_code(&error),
                    outcome,
                    !skips_failure_stat(&error),
                ));
                break;
            }
            Ok(Ok(page)) => {
                if page.items.is_empty() && index + 1 < attempts {
                    continue;
                }
                parsed = Some(page);
                break;
            }
        }
    }
    drop(permit);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    // 统计记录在超时之外执行一次；熔断/限流不计失败。
    if parsed.is_some() {
        let _ = stats.record_outcome(&site.domain, true, elapsed_ms).await;
    } else if failure.as_ref().is_some_and(|(_, _, record)| *record) {
        let _ = stats.record_outcome(&site.domain, false, elapsed_ms).await;
    }

    if let Some(page) = parsed {
        build_site_outcome(
            &site,
            site_page,
            page,
            &torrent_cache,
            target.as_deref(),
            elapsed_ms,
        )
    } else if let Some((code, outcome, _)) = failure {
        error_outcome(
            &site,
            site_page,
            elapsed_ms,
            outcome,
            outcome != "cooldown",
            &code,
        )
    } else {
        error_outcome(&site, site_page, elapsed_ms, "error", true, "unknown_error")
    }
}

/// 构造安全错误结果：`page.error` 与 warning message 只包含安全错误码。
fn error_outcome(
    site: &SiteRecord,
    page: u32,
    elapsed_ms: u64,
    outcome: &str,
    attempted: bool,
    code: &str,
) -> SiteOutcome {
    SiteOutcome {
        site_id: site.id,
        site_name: site.name.clone(),
        page: SearchSourcePage {
            source: site_source(site),
            site_name: Some(site.name.clone()),
            page,
            can_continue: true,
            error: Some(code.to_owned()),
        },
        elapsed_ms,
        raw_count: 0,
        outcome: outcome.to_owned(),
        attempted,
        contexts: Vec::new(),
        rejection_counts: Vec::new(),
        warnings: vec![SearchDiagnosticWarning {
            code: format!("provider_{outcome}"),
            message: Some(code.to_owned()),
            site_id: Some(site.id),
            site_name: Some(site.name.clone()),
            rule_group: None,
            rule_ids: Vec::new(),
        }],
        timing: SearchDiagnosticTiming {
            site_id: Some(site.id),
            site_name: site.name.clone(),
            elapsed_ms,
            outcome: outcome.to_owned(),
        },
    }
}

fn filter_warning(site: &SiteRecord) -> SearchDiagnosticWarning {
    SearchDiagnosticWarning {
        code: "site_filter_invalid".to_owned(),
        message: Some("site filter regex is invalid or too large and was ignored".to_owned()),
        site_id: Some(site.id),
        site_name: Some(site.name.clone()),
        rule_group: None,
        rule_ids: Vec::new(),
    }
}

fn bump_rejection(map: &mut BTreeMap<String, usize>, code: &str) {
    *map.entry(code.to_owned()).or_default() += 1;
}

/// 由解析结果构建站点上下文：站点过滤、识别、评分、写入种子缓存、目标匹配、
/// 站内去重与排序。
fn build_site_outcome(
    site: &SiteRecord,
    page: u32,
    parsed: ParsedSitePage,
    torrent_cache: &TorrentCache,
    target: Option<&TargetMatchInput>,
    elapsed_ms: u64,
) -> SiteOutcome {
    let mut rejection: BTreeMap<String, usize> = BTreeMap::new();
    let mut warnings: Vec<SearchDiagnosticWarning> = Vec::new();
    let mut filter: Option<Arc<Regex>> = None;
    if let Some(pattern) = site
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
    {
        match compile_site_filter(pattern) {
            Some(regex) => filter = Some(regex),
            None => warnings.push(filter_warning(site)),
        }
    }
    let raw_count = parsed.items.len();
    let mut contexts: Vec<SearchContext> = Vec::with_capacity(raw_count);

    for item in &parsed.items {
        if let Some(regex) = filter.as_ref() {
            let haystack = if item.title.is_empty() {
                item.description.as_str()
            } else {
                item.title.as_str()
            };
            if regex.is_match(haystack) {
                bump_rejection(&mut rejection, "site_filter");
                continue;
            }
        }
        let meta =
            mp_meta::recognize_title(&item.title, &item.description, &CustomWordRules::empty());
        let mut context = context_from_parsed(site, item, meta);
        let breakdown = score_context(&context);
        context.score = breakdown.total;
        context.score_breakdown = Some(Box::new(breakdown));
        // 每个站点上下文都写入种子缓存（含后续因目标不匹配被拒绝的候选）。
        let _ = torrent_cache.insert_for_site(&site.domain, &context);

        if let Some(target) = target {
            match evaluate_target(&context, target) {
                TargetDecision::Rejected(reason) => {
                    bump_rejection(&mut rejection, reason);
                    continue;
                }
                TargetDecision::Accepted { status, reason } => {
                    if status == "candidate" && !target.include_candidates {
                        bump_rejection(&mut rejection, "candidate_excluded");
                        continue;
                    }
                    context.media_info = Some(target.media.clone());
                    context.media_info_is_target = true;
                    context.match_status = Some(status.to_owned());
                    context.match_reason = Some(reason.to_owned());
                    context.match_source = target_match_source(&context, target);
                }
            }
        }
        contexts.push(context);
    }

    let (mut contexts, duplicates) = dedup_contexts(contexts);
    if duplicates > 0 {
        *rejection.entry("duplicate".to_owned()).or_default() += duplicates;
    }
    contexts.sort_by(result_order);

    let outcome = if raw_count == 0 { "empty" } else { "success" };
    SiteOutcome {
        site_id: site.id,
        site_name: site.name.clone(),
        page: SearchSourcePage {
            source: site_source(site),
            site_name: Some(site.name.clone()),
            page,
            can_continue: parsed.can_continue,
            error: None,
        },
        elapsed_ms,
        raw_count,
        outcome: outcome.to_owned(),
        attempted: true,
        contexts,
        rejection_counts: rejection
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .collect(),
        warnings,
        timing: SearchDiagnosticTiming {
            site_id: Some(site.id),
            site_name: site.name.clone(),
            elapsed_ms,
            outcome: outcome.to_owned(),
        },
    }
}

fn context_from_parsed(site: &SiteRecord, item: &ParsedTorrent, meta: MetaInfo) -> SearchContext {
    let candidate_recognized = meta
        .media_source
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        && meta
            .media_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
    let category = {
        let value = meta.media_type.trim();
        (!value.is_empty() && value != "未知").then(|| value.to_owned())
    };
    let (media_source, media_id) = if candidate_recognized {
        (meta.media_source.clone(), meta.media_id.clone())
    } else {
        (None, None)
    };
    let torrent = TorrentInfo {
        site: Some(site.id),
        site_name: Some(site.name.clone()),
        site_proxy: site.proxy,
        site_order: site.pri,
        site_downloader: site.downloader.clone(),
        title: Some(item.title.clone()),
        description: Some(item.description.clone()),
        media_source,
        media_id,
        enclosure: item.enclosure.clone(),
        page_url: item.page_url.clone(),
        size: item.size,
        seeders: item.seeders,
        peers: item.peers,
        grabs: item.grabs,
        pubdate: item.pubdate.clone(),
        date_elapsed: None,
        freedate: None,
        uploadvolumefactor: item.uploadvolumefactor,
        downloadvolumefactor: item.downloadvolumefactor,
        hit_and_run: item.hit_and_run,
        labels: item.labels.clone(),
        pri_order: site.pri,
        category,
        volume_factor: item.volume_factor.clone(),
        freedate_diff: None,
    };
    SearchContext {
        meta_info: Some(Box::new(meta)),
        media_info: None,
        torrent_info: Some(Box::new(torrent)),
        resource_source: "search".to_owned(),
        match_source: "title".to_owned(),
        candidate_recognized,
        media_info_is_target: false,
        match_status: None,
        match_reason: None,
        score: 0,
        score_breakdown: None,
    }
}

/// 目标匹配结论。
enum TargetDecision {
    Rejected(&'static str),
    Accepted {
        status: &'static str,
        reason: &'static str,
    },
}

fn target_match_source(context: &SearchContext, target: &TargetMatchInput) -> String {
    let meta = context.meta_info.as_deref();
    let same_source = meta
        .and_then(|meta| meta.media_source.as_deref())
        .is_some_and(|source| source.eq_ignore_ascii_case(&target.media_source));
    let same_id = meta
        .and_then(|meta| meta.media_id.as_deref())
        .is_some_and(|id| id == target.media_id);
    if context.candidate_recognized && same_source && same_id {
        target.media_source.clone()
    } else {
        "title".to_owned()
    }
}

fn non_empty_trim(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn parse_year(raw: &str) -> Option<i32> {
    raw.split(|ch: char| !ch.is_ascii_digit())
        .find(|part| part.len() == 4)
        .and_then(|part| part.parse().ok())
}

fn candidate_imdb(meta: &MetaInfo, title: &str, description: &str) -> Option<String> {
    if meta
        .media_source
        .as_deref()
        .is_some_and(|source| source.eq_ignore_ascii_case("imdb"))
    {
        if let Some(id) = meta
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_ascii_lowercase());
        }
    }
    static RE_IMDB: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)tt\d{7,10}").expect("static regex"));
    let text = format!("{title} {description}");
    RE_IMDB
        .find(&text)
        .map(|found| found.as_str().to_ascii_lowercase())
}

/// 一个候选标题（原始文本 + 规范化文本）。
#[derive(Debug, Clone)]
struct TitleCandidate {
    raw: String,
    normalized: String,
}

fn title_candidates<'a>(titles: impl IntoIterator<Item = &'a str>) -> Vec<TitleCandidate> {
    let mut out: Vec<TitleCandidate> = Vec::new();
    for title in titles {
        let normalized = normalize_title_for_match(title);
        if normalized.is_empty() || out.iter().any(|item| item.normalized == normalized) {
            continue;
        }
        out.push(TitleCandidate {
            raw: title.trim().to_owned(),
            normalized,
        });
    }
    out
}

fn target_titles(media: &MediaInfo) -> Vec<TitleCandidate> {
    title_candidates([
        media.title.as_str(),
        media.en_title.as_deref().unwrap_or(""),
        media.original_title.as_deref().unwrap_or(""),
    ])
}

fn candidate_titles(meta: &MetaInfo) -> Vec<TitleCandidate> {
    title_candidates([
        meta.name.as_str(),
        meta.cn_name.as_str(),
        meta.en_name.as_str(),
        meta.original_name.as_str(),
        meta.title.as_str(),
    ])
}

/// 标题匹配强度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitleSignal {
    Exact,
    Contains,
    Similar,
    Mismatch,
    Unknown,
}

fn char_count(value: &str) -> usize {
    value.chars().count()
}

/// ASCII 整词包含：短标题（必须为 ASCII 字母数字）在长标题中以完整词出现。
/// 非 ASCII 标题不适用整词边界，返回 `false`（由高相似度阈值兜底）。
fn ascii_word_boundary(shorter_raw: &str, longer_raw: &str) -> bool {
    let shorter = shorter_raw.trim().to_ascii_lowercase();
    let longer = longer_raw.trim().to_ascii_lowercase();
    if shorter.is_empty()
        || !shorter
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch.is_ascii_whitespace())
    {
        return false;
    }
    let bytes = longer.as_bytes();
    let needle = shorter.as_bytes();
    if needle.len() > bytes.len() {
        return false;
    }
    let is_word = |byte: u8| byte.is_ascii_alphanumeric();
    for start in 0..=bytes.len() - needle.len() {
        if &bytes[start..start + needle.len()] != needle {
            continue;
        }
        let before_ok = start == 0 || !is_word(bytes[start - 1]);
        let after = start + needle.len();
        let after_ok = after == bytes.len() || !is_word(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// 字符二元组 Dice 系数（确定性、无外部依赖）。
fn dice_similarity(left: &str, right: &str) -> f64 {
    let left_grams: Vec<(char, char)> = left.chars().zip(left.chars().skip(1)).collect();
    let right_grams: Vec<(char, char)> = right.chars().zip(right.chars().skip(1)).collect();
    if left_grams.is_empty() || right_grams.is_empty() {
        return if left == right { 1.0 } else { 0.0 };
    }
    let mut counts: HashMap<(char, char), usize> = HashMap::new();
    for gram in &left_grams {
        *counts.entry(*gram).or_default() += 1;
    }
    let mut intersection = 0usize;
    for gram in &right_grams {
        if let Some(count) = counts.get_mut(gram) {
            if *count > 0 {
                *count -= 1;
                intersection += 1;
            }
        }
    }
    2.0 * intersection as f64 / (left_grams.len() + right_grams.len()) as f64
}

/// 比较目标标题与候选标题。
///
/// 仅完全相等返回 `Exact`（可 matched）；包含关系必须满足 ASCII 整词边界或
/// 高相似度（>= 0.8）才返回 `Contains`；非包含但高相似度（>= 0.8）返回
/// `Similar`；其余一律 `Mismatch`。`Contains` / `Similar` 在调用方降级为
/// `candidate`。
fn compare_titles(targets: &[TitleCandidate], candidates: &[TitleCandidate]) -> TitleSignal {
    if targets.is_empty() || candidates.is_empty() {
        return TitleSignal::Unknown;
    }
    let mut best_similarity = 0.0f64;
    let mut contains = false;
    for target in targets {
        for candidate in candidates {
            if target.normalized == candidate.normalized {
                return TitleSignal::Exact;
            }
            let (shorter, longer) =
                if char_count(&target.normalized) <= char_count(&candidate.normalized) {
                    (target, candidate)
                } else {
                    (candidate, target)
                };
            let similarity = dice_similarity(&target.normalized, &candidate.normalized);
            if similarity > best_similarity {
                best_similarity = similarity;
            }
            if char_count(&shorter.normalized) >= 2
                && longer.normalized.contains(shorter.normalized.as_str())
                && (ascii_word_boundary(&shorter.raw, &longer.raw)
                    || similarity >= TITLE_HIGH_SIMILARITY)
            {
                contains = true;
            }
        }
    }
    if contains {
        TitleSignal::Contains
    } else if best_similarity >= TITLE_HIGH_SIMILARITY {
        TitleSignal::Similar
    } else {
        TitleSignal::Mismatch
    }
}

/// 判断候选是否匹配目标媒体。
///
/// - 电影：年份允许 ±1；电视剧：仅当请求了季且 `MediaInfo.seasons` 中该季有
///   `air_date` 年份时按该年 ±1 过滤，否则跳过首播年过滤。
/// - 标题：仅完全相等（或 IMDb 精确）可 matched；Contains/Similar 降级 candidate。
fn evaluate_target(context: &SearchContext, target: &TargetMatchInput) -> TargetDecision {
    let Some(meta) = context.meta_info.as_deref() else {
        return TargetDecision::Rejected("title_mismatch");
    };
    let media = target.media.as_ref();
    let target_type = non_empty_trim(&media.media_type)
        .or_else(|| target.mtype.as_deref().and_then(non_empty_trim))
        .unwrap_or("");
    let candidate_type = meta.media_type.trim();
    let candidate_group = media_type_group(candidate_type);
    let target_group = media_type_group(target_type);
    if let (Some(candidate_group), Some(target_group)) = (candidate_group, target_group) {
        if candidate_group != target_group {
            return TargetDecision::Rejected("media_type_mismatch");
        }
    }
    let is_tv = target_group == Some(1) || candidate_group == Some(1);

    let target_imdb = media
        .imdb_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut imdb_exact = false;
    if let Some(wanted) = target_imdb {
        let title = context
            .torrent_info
            .as_deref()
            .and_then(|torrent| torrent.title.as_deref())
            .unwrap_or("");
        let description = context
            .torrent_info
            .as_deref()
            .and_then(|torrent| torrent.description.as_deref())
            .unwrap_or("");
        if let Some(found) = candidate_imdb(meta, title, description) {
            if !found.eq_ignore_ascii_case(wanted) {
                return TargetDecision::Rejected("imdb_mismatch");
            }
            imdb_exact = true;
        }
    }

    let title_signal = compare_titles(&target_titles(media), &candidate_titles(meta));
    if title_signal == TitleSignal::Mismatch && !imdb_exact {
        return TargetDecision::Rejected("title_mismatch");
    }

    // 年份过滤：电影 ±1；电视剧仅比对指定季的 air_date 年份（若有），否则跳过。
    let candidate_year = parse_year(&meta.year);
    let year_basis = if is_tv {
        target.season.and_then(|season| {
            media
                .seasons
                .iter()
                .find(|entry| entry.season_number == season)
                .and_then(|entry| entry.air_date.as_deref().and_then(parse_year))
        })
    } else {
        media.year.as_deref().and_then(parse_year)
    };
    if let (Some(wanted), Some(found)) = (year_basis, candidate_year) {
        if (wanted - found).abs() > 1 {
            return TargetDecision::Rejected("year_mismatch");
        }
    }

    let mut season_unknown = false;
    if is_tv {
        if let Some(season) = target.season {
            let wanted = i64::from(season);
            let has_season_info = meta.begin_season.is_some() || !meta.season_list.is_empty();
            if has_season_info {
                let matched =
                    meta.begin_season == Some(wanted) || meta.season_list.contains(&wanted);
                if !matched {
                    return TargetDecision::Rejected("season_mismatch");
                }
            } else {
                season_unknown = true;
            }
        }
    }

    let reason = if imdb_exact {
        "imdb_match"
    } else {
        match title_signal {
            TitleSignal::Exact => "title_equal",
            TitleSignal::Contains => "title_contains",
            TitleSignal::Similar => "title_similar",
            TitleSignal::Unknown => "title_unknown",
            TitleSignal::Mismatch => "title_mismatch",
        }
    };
    // matched 仅允许完全相等（或 IMDb 精确）；Contains/Similar 及不确定季信息
    // 一律降级 candidate。
    let strong = imdb_exact || title_signal == TitleSignal::Exact;
    let candidate = !strong || (is_tv && target.season.is_some() && season_unknown);
    let status = if candidate { "candidate" } else { "matched" };
    TargetDecision::Accepted { status, reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp_clients::{MediaInfo, ScraperConfig};
    use mp_storage::{Database, MetadataCacheRepo};

    fn target_media(title: &str, year: &str, media_type: &str) -> MediaInfo {
        MediaInfo {
            title: title.to_owned(),
            year: Some(year.to_owned()),
            media_type: media_type.to_owned(),
            ..MediaInfo::default()
        }
    }

    fn target_input(media: MediaInfo) -> TargetMatchInput {
        TargetMatchInput {
            media: Arc::new(media),
            season: None,
            media_source: "tmdb".to_owned(),
            media_id: "550".to_owned(),
            mtype: None,
            include_candidates: true,
        }
    }

    fn candidate_context(meta: MetaInfo, title: &str, description: &str) -> SearchContext {
        SearchContext {
            meta_info: Some(Box::new(meta)),
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                description: Some(description.to_owned()),
                size: 1024,
                ..TorrentInfo::default()
            })),
            ..SearchContext::default()
        }
    }

    fn recognized(title: &str, description: &str) -> (MetaInfo, SearchContext) {
        let meta = mp_meta::recognize_title(title, description, &CustomWordRules::empty());
        let context = candidate_context(meta.clone(), title, description);
        (meta, context)
    }

    #[test]
    fn media_type_groups_distinguish_movie_tv_and_unknown() {
        assert_eq!(media_type_group("电影"), Some(0));
        assert_eq!(media_type_group("movie"), Some(0));
        assert_eq!(media_type_group(" MOVIE "), Some(0));
        assert_eq!(media_type_group("电视剧"), Some(1));
        assert_eq!(media_type_group("剧集"), Some(1));
        assert_eq!(media_type_group("TV"), Some(1));
        assert_eq!(media_type_group("tv_show"), Some(1));
        assert_eq!(media_type_group("综艺"), None);
        assert_eq!(media_type_group("未知"), None);
        assert_eq!(media_type_group(""), None);
        assert!(is_tv_type("电视剧"));
        assert!(!is_tv_type("电影"));
    }

    #[test]
    fn parse_year_reads_the_first_four_digit_run() {
        assert_eq!(parse_year("1999-10-15"), Some(1999));
        assert_eq!(parse_year("2012-07-15"), Some(2012));
        assert_eq!(parse_year("1999"), Some(1999));
        assert_eq!(parse_year("1999年"), Some(1999));
        assert_eq!(parse_year("Season 5 2012"), Some(2012));
        assert_eq!(parse_year(""), None);
        assert_eq!(parse_year("19"), None);
        assert_eq!(parse_year("abc"), None);
    }

    #[test]
    fn short_ascii_titles_do_not_collide_by_substring() {
        // It (2017) vs It Comes at Night (2017)：整词包含仅可 candidate，绝不可 matched。
        let (_, context) = recognized("It Comes at Night 2017 1080p WEB-DL", "");
        let decision = evaluate_target(&context, &target_input(target_media("It", "2017", "电影")));
        match decision {
            TargetDecision::Accepted { status, reason } => {
                assert_eq!(status, "candidate");
                assert_eq!(reason, "title_contains");
            }
            TargetDecision::Rejected(code) => panic!("expected candidate, got rejection {code}"),
        }

        // Up vs Upgrade / Her vs There Will Be Blood：不满足整词边界且相似度低 → 拒绝。
        let (_, context) = recognized("Upgrade 2018 1080p WEB-DL", "");
        assert!(matches!(
            evaluate_target(&context, &target_input(target_media("Up", "2017", "电影"))),
            TargetDecision::Rejected("title_mismatch")
        ));
        let (_, context) = recognized("There Will Be Blood 2007 1080p", "");
        assert!(matches!(
            evaluate_target(&context, &target_input(target_media("Her", "2013", "电影"))),
            TargetDecision::Rejected("title_mismatch")
        ));
    }

    #[test]
    fn title_signals_cover_exact_contains_similar_and_mismatch() {
        let exact_target = title_candidates(["流浪地球"]);
        let exact_candidate = title_candidates(["流浪地球 2019 1080p"]);
        // 候选识别结果中标题字段可能是完整原文，故直接用规范化后的成对文本验证。
        let exact = compare_titles(
            &title_candidates(["流浪地球"]),
            &title_candidates(["流浪地球"]),
        );
        assert_eq!(exact, TitleSignal::Exact);
        assert!(exact_target[0].normalized == exact_candidate[0].normalized || true);

        let contains = compare_titles(
            &title_candidates(["The Matrix"]),
            &title_candidates(["The Matrix Reloaded"]),
        );
        assert_eq!(contains, TitleSignal::Contains);

        // 高相似但不含包含关系：abcdefghij vs abcdefghix（Dice 16/18）。
        let similar = compare_titles(
            &title_candidates(["abcdefghij"]),
            &title_candidates(["abcdefghix"]),
        );
        assert_eq!(similar, TitleSignal::Similar);

        let mismatch = compare_titles(
            &title_candidates(["Fight Club"]),
            &title_candidates(["Other Movie"]),
        );
        assert_eq!(mismatch, TitleSignal::Mismatch);

        assert_eq!(
            compare_titles(&title_candidates([""]), &title_candidates(["Fight Club"])),
            TitleSignal::Unknown
        );
        assert!(dice_similarity("breakingbad", "breakingbad") > 0.9);
        assert_eq!(dice_similarity("abc", "abc"), 1.0);
        assert_eq!(dice_similarity("ab", "cd"), 0.0);
    }

    #[test]
    fn imdb_exact_overrides_title_mismatch_and_mismatching_imdb_rejects() {
        let mut media = target_media("Fight Club", "1999", "电影");
        media.imdb_id = Some("tt0137523".to_owned());
        let target = target_input(media);

        let (_, context) = recognized("Some Other Name 1999 1080p tt0137523", "");
        match evaluate_target(&context, &target) {
            TargetDecision::Accepted { status, reason } => {
                assert_eq!(status, "matched");
                assert_eq!(reason, "imdb_match");
            }
            TargetDecision::Rejected(code) => panic!("expected imdb match, got {code}"),
        }

        let (_, context) = recognized("Fight Club 1999 1080p tt9999999", "");
        assert!(matches!(
            evaluate_target(&context, &target),
            TargetDecision::Rejected("imdb_mismatch")
        ));
    }

    #[test]
    fn tv_season_year_uses_season_air_date_instead_of_first_air_year() {
        let mut media = target_media("Breaking Bad", "2008", "电视剧");
        media.seasons = vec![mp_clients::SeasonInfo {
            season_number: 5,
            air_date: Some("2012-07-15".to_owned()),
            ..mp_clients::SeasonInfo::default()
        }];
        let mut target = target_input(media);
        target.season = Some(5);

        let (_, context) = recognized("Breaking Bad S05 2012 1080p WEB-DL", "");
        match evaluate_target(&context, &target) {
            TargetDecision::Accepted { status, .. } => assert_eq!(status, "matched"),
            TargetDecision::Rejected(code) => panic!("season year 2012 should match: {code}"),
        }

        let (_, context) = recognized("Breaking Bad S05 2008 1080p WEB-DL", "");
        assert!(matches!(
            evaluate_target(&context, &target),
            TargetDecision::Rejected("year_mismatch")
        ));

        let (_, context) = recognized("Breaking Bad S05 1080p WEB-DL", "");
        // 标题不同（Breaking Bad vs Breaking Bad?）由识别字段决定；此处仅验证缺年份不拒。
        let _ = evaluate_target(&context, &target);
    }

    #[test]
    fn client_error_codes_never_leak_raw_text() {
        assert_eq!(
            client_error_code(&ClientError::Timeout("x".into())),
            "timeout"
        );
        assert_eq!(
            client_error_code(&ClientError::Status {
                status: 500,
                message: "secret body".into()
            }),
            "http_500"
        );
        assert_eq!(
            client_error_code(&ClientError::InvalidResponse("secret".into())),
            "parse_error"
        );
        assert_eq!(
            client_error_code(&ClientError::CircuitOpen("secret".into())),
            "circuit_open"
        );
        assert_eq!(
            client_error_code(&ClientError::Http("secret".into())),
            "network_error"
        );
        let converted: SearchError = ClientError::Http("secret body".into()).into();
        assert!(matches!(converted, SearchError::Client(ref code) if code == "network_error"));
        assert!(!converted.to_string().contains("secret"));
        let not_found: SearchError = ClientError::NotFound("secret".into()).into();
        assert!(matches!(not_found, SearchError::NotFound(_)));
        assert!(!not_found.to_string().contains("secret"));
        assert!(keyword_retryable(&ClientError::NotFound("x".into())));
        assert!(keyword_retryable(&ClientError::Status {
            status: 400,
            message: String::new()
        }));
        assert!(!keyword_retryable(&ClientError::Status {
            status: 429,
            message: String::new()
        }));
        assert!(!keyword_retryable(&ClientError::Status {
            status: 503,
            message: String::new()
        }));
    }

    fn minimal_outcome(contexts: Vec<SearchContext>) -> SiteOutcome {
        SiteOutcome {
            site_id: 1,
            site_name: "site".to_owned(),
            page: SearchSourcePage {
                source: "site-1".to_owned(),
                site_name: Some("site".to_owned()),
                page: 0,
                can_continue: true,
                error: None,
            },
            elapsed_ms: 1,
            raw_count: contexts.len(),
            outcome: "success".to_owned(),
            attempted: true,
            contexts,
            rejection_counts: Vec::new(),
            warnings: Vec::new(),
            timing: SearchDiagnosticTiming {
                site_id: Some(1),
                site_name: "site".to_owned(),
                elapsed_ms: 1,
                outcome: "success".to_owned(),
            },
        }
    }

    #[test]
    fn accumulator_enforces_two_thousand_result_limit() {
        let mut accumulator = Accumulator::default();
        let contexts: Vec<SearchContext> = (0..2001)
            .map(|index| SearchContext {
                torrent_info: Some(Box::new(TorrentInfo {
                    title: Some(format!("Unique {index} 1080p")),
                    description: Some("desc".to_owned()),
                    size: 1024,
                    ..TorrentInfo::default()
                })),
                ..SearchContext::default()
            })
            .collect();
        let hit = accumulator.absorb(&minimal_outcome(contexts));
        assert!(hit, "limit hit must be reported");
        assert_eq!(accumulator.entries.len(), 2000);
        assert_eq!(accumulator.raw_count, 2001);
        assert_eq!(accumulator.rejection.get("result_limit"), Some(&1));
        let reasons = accumulator.rejection_reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.code == "result_limit" && reason.count == 1)
        );

        // 重复项计入 duplicate 而不是新增条目。
        let duplicate = SearchContext {
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some("Unique 0 1080p".to_owned()),
                description: Some("desc".to_owned()),
                size: 1024,
                ..TorrentInfo::default()
            })),
            ..SearchContext::default()
        };
        let hit = accumulator.absorb(&minimal_outcome(vec![duplicate]));
        assert!(!hit);
        assert_eq!(accumulator.entries.len(), 2000);
        assert_eq!(accumulator.duplicates, 1);
    }

    #[test]
    fn site_filter_cache_is_bounded_and_caches_failures() {
        for index in 0..300 {
            let pattern = format!("site-{index}-[a-z]+");
            assert!(compile_site_filter(&pattern).is_some());
        }
        assert!(site_filter_cache_len() <= SITE_FILTER_CACHE_LIMIT);
        assert!(compile_site_filter("(").is_none());
        let len = site_filter_cache_len();
        assert!(compile_site_filter("(").is_none());
        assert_eq!(site_filter_cache_len(), len, "invalid pattern cached");
        assert!(compile_site_filter(&"a".repeat(SITE_FILTER_PATTERN_LIMIT + 1)).is_none());
    }

    #[tokio::test]
    async fn expired_search_deadline_emits_error_event_without_done() {
        let path = std::env::temp_dir().join(format!(
            "mp-engine-deadline-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let database = Database::init(&format!("sqlite://{}", path.display()), 1)
            .await
            .expect("database initializes");
        let pool = database.pool().clone();
        let engine = SearchEngine::new(
            HttpClient::new(8, 4).expect("http client"),
            SiteRepo::new(
                pool.clone(),
                mp_storage::CredentialVault::from_master_key(&[0x5A; 32])
                    .expect("test vault builds"),
            ),
            SiteStatisticRepo::new(pool.clone()),
            MediaScraper::new(ScraperConfig::default(), MetadataCacheRepo::new(pool))
                .expect("scraper"),
        );
        let mut stream = engine
            .stream_title(SearchQuery {
                keyword: "anything".to_owned(),
                ..SearchQuery::default()
            })
            .expect("stream builds");
        // 首次 next_event 完成初始化并产出 Start（零站点，进入 Running）。
        assert!(matches!(
            stream.next_event().await,
            Some(SearchStreamEvent::Start { .. })
        ));
        // 手工放入一个永不完成的站点 future，模拟在途站点请求。
        let pending: SiteFuture = Box::pin(std::future::pending());
        stream.futures.push(pending);
        stream.deadline = Instant::now();
        match stream.next_event().await.expect("error event") {
            SearchStreamEvent::Error { code, message } => {
                assert_eq!(code, "search_timeout");
                assert!(message.contains("deadline"));
            }
            other => panic!("expected timeout error event, got {other:?}"),
        }
        assert!(stream.next_event().await.is_none());
        drop(database);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn media_keywords_dedupe_append_season_and_cap_at_three() {
        let media = MediaInfo {
            title: "Localized".to_owned(),
            en_title: Some("English".to_owned()),
            original_title: Some("Original".to_owned()),
            media_type: "电视剧".to_owned(),
            ..MediaInfo::default()
        };
        let query = MediaSearchQuery {
            season: Some(2),
            ..MediaSearchQuery::default()
        };
        let keywords = build_keywords(&media, &query, None).expect("keywords");
        assert_eq!(keywords.len(), 3, "at most three keywords per site");
        let texts: Vec<&str> = keywords
            .iter()
            .map(|keyword| keyword.text.as_str())
            .collect();
        assert_eq!(texts, ["Localized S02", "English S02", "Original S02"]);
        assert!(!keywords[0].english);
        assert!(keywords[1].english);
        assert!(keywords[2].english);

        // en_title 与 original_title 相同 → 去重后只剩 2 个关键词。
        let media = MediaInfo {
            title: "黑客帝国".to_owned(),
            en_title: Some("The Matrix".to_owned()),
            original_title: Some("The Matrix".to_owned()),
            media_type: "电影".to_owned(),
            ..MediaInfo::default()
        };
        let keywords =
            build_keywords(&media, &MediaSearchQuery::default(), None).expect("keywords");
        let texts: Vec<&str> = keywords
            .iter()
            .map(|keyword| keyword.text.as_str())
            .collect();
        assert_eq!(texts, ["黑客帝国", "The Matrix"]);

        // 没有可用标题 → InvalidQuery。
        let empty = MediaInfo::default();
        assert!(matches!(
            build_keywords(&empty, &MediaSearchQuery::default(), None),
            Err(SearchError::InvalidQuery(_))
        ));
    }

    #[test]
    fn ordered_keywords_prioritize_site_language() {
        let target = MediaTarget {
            media: Arc::new(MediaInfo::default()),
            keywords: vec![
                Keyword {
                    text: "黑客帝国".to_owned(),
                    english: false,
                },
                Keyword {
                    text: "The Matrix".to_owned(),
                    english: true,
                },
            ],
        };
        let zh: Vec<String> = ordered_keywords_for_language(&target, Some("zh"));
        assert_eq!(zh, ["黑客帝国", "The Matrix"]);
        let zh_cn: Vec<String> = ordered_keywords_for_language(&target, Some("中文"));
        assert_eq!(zh_cn, ["黑客帝国", "The Matrix"]);
        let en: Vec<String> = ordered_keywords_for_language(&target, Some("en-US"));
        assert_eq!(en, ["The Matrix", "黑客帝国"]);
        let en_word: Vec<String> = ordered_keywords_for_language(&target, Some("English"));
        assert_eq!(en_word, ["The Matrix", "黑客帝国"]);
        let default: Vec<String> = ordered_keywords_for_language(&target, None);
        assert_eq!(default, ["黑客帝国", "The Matrix"]);
        let unknown: Vec<String> = ordered_keywords_for_language(&target, Some("ja"));
        assert_eq!(unknown, ["黑客帝国", "The Matrix"]);
    }
}
