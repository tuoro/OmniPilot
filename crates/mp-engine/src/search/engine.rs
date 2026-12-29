//! 流式搜索编排。
//!
//! 设计要点：
//! - 站点抓取使用 `FuturesUnordered<Pin<Box<dyn Future + Send>>>`，不使用
//!   `tokio::spawn`；丢弃 [`SearchStream`] 会取消所有在途站点 future。
//! - 每次搜索持有独立的 `Arc<Semaphore>::new(8)`，站点请求前获取 owned permit。
//! - 站点失败（超时/熔断/限流/HTTP/解析）只影响该站点的诊断与统计，不取消
//!   其它站点；完成的站点结果立即以 `Site` + `SiteResults` 事件交付。
//! - 站点超时钳制在 3..=60 秒。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::stream::{FuturesUnordered, StreamExt};
use mp_clients::site_indexer::{ParsedSitePage, ParsedTorrent, SiteIndexer, SiteTestResult};
use mp_clients::{ClientError, HttpClient, MediaInfo, MediaScraper};
use mp_meta::{CustomWordRules, MetaInfo};
use mp_storage::{SiteRecord, SiteRepo, SiteStatisticRepo, StorageError};
use regex::{Regex, RegexBuilder};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::search::cache::{
    SearchLastContext, SearchResultCache, TorrentCache, TorrentReidentifyData,
};
use crate::search::dedup::{
    dedup_contexts, dedup_key, is_better, normalize_title_for_match, result_order,
};
use crate::search::scorer::score_context;
use crate::search::types::{
    MediaSearchQuery, SearchContext, SearchDiagnosticCounts, SearchDiagnosticRejection,
    SearchDiagnosticSite, SearchDiagnosticTiming, SearchDiagnosticWarning, SearchDiagnostics,
    SearchOutcome, SearchQuery, SearchSourcePage, SearchStreamEvent, TorrentInfo,
};

/// 每次搜索的站点并发上限。
const SITE_CONCURRENCY: usize = 8;
/// 站点超时下限（秒）。
const SITE_TIMEOUT_MIN_SECS: i64 = 3;
/// 站点超时上限（秒）。
const SITE_TIMEOUT_MAX_SECS: i64 = 60;
/// 站点过滤正则的编译大小上限（1 MiB）。
const SITE_FILTER_SIZE_LIMIT: usize = 1 << 20;
/// 站点过滤正则原文长度上限（防止超长原文在编译前占用内存）。
const SITE_FILTER_PATTERN_LIMIT: usize = 64 * 1024;
/// 媒体搜索每页默认条数（`count == 0` 时）。
const MEDIA_DEFAULT_COUNT: u32 = 1;

static NEXT_SEARCH_ID: AtomicU64 = AtomicU64::new(0);

/// 搜索子系统统一错误。
#[derive(Debug, Clone, thiserror::Error)]
pub enum SearchError {
    /// 存储层错误（站点读取、统计写入等）。
    #[error("storage error: {0}")]
    Storage(String),
    /// 外部客户端错误（站点请求、媒体刮削等）。
    #[error("client error: {0}")]
    Client(String),
    /// 目标不存在（站点主键无效等）。
    #[error("not found: {0}")]
    NotFound(String),
    /// 请求参数不合法。
    #[error("invalid query: {0}")]
    InvalidQuery(String),
    /// 搜索流在 `Done` 事件之前结束。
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
        Self::Client(error.to_string())
    }
}

/// 站点搜索编排引擎。
///
/// 持有站点索引器、站点仓储、站点统计仓储、媒体刮削器与两个内存缓存。
/// 克隆共享同一组缓存（`moka` 内部为 `Arc`）。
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
    ///
    /// 媒体详情获取失败时直接返回 [`SearchError::Client`]；流式版本
    /// （[`Self::stream_media`]）会在初始化阶段把该错误记录为流失败。
    pub async fn search_media(
        &self,
        query: MediaSearchQuery,
    ) -> Result<SearchOutcome, SearchError> {
        validate_media_query(&query)?;
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let target = self.resolve_media_target(&query).await?;
        let stream = self
            .build_stream(StreamKind::Media { query }, Some(target))?
            .with_request(user_id, params);
        collect_stream(stream).await
    }

    /// 创建标题搜索流（同步返回；站点列表在首次 `next_event` 时加载）。
    pub fn stream_title(&self, query: SearchQuery) -> Result<SearchStream, SearchError> {
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let kind = StreamKind::Title {
            keyword: query.keyword,
            mtype: query.mtype,
            page: query.page,
            site_ids: query.site_ids,
        };
        self.build_stream(kind, None)
            .map(|stream| stream.with_request(user_id, params))
    }

    /// 创建媒体精确搜索流（同步返回；媒体详情与站点列表在首次 `next_event`
    /// 时解析）。
    pub fn stream_media(&self, query: MediaSearchQuery) -> Result<SearchStream, SearchError> {
        validate_media_query(&query)?;
        let params = serde_json::to_value(&query).unwrap_or(serde_json::Value::Null);
        let user_id = query.user_id;
        let stream = self.build_stream(StreamKind::Media { query }, None)?;
        Ok(stream.with_request(user_id, params))
    }

    fn build_stream(
        &self,
        kind: StreamKind,
        target: Option<MediaTarget>,
    ) -> Result<SearchStream, SearchError> {
        let search_id = next_search_id();
        Ok(SearchStream {
            engine: self.clone(),
            kind,
            search_id: search_id.clone(),
            user_id: None,
            params: serde_json::Value::Null,
            phase: Phase::Init,
            target,
            semaphore: Arc::new(Semaphore::new(SITE_CONCURRENCY)),
            futures: FuturesUnordered::new(),
            pending: VecDeque::new(),
            accumulator: Accumulator::default(),
            diagnostics: SearchDiagnostics {
                search_id,
                ..SearchDiagnostics::default()
            },
            total_sites: 0,
            init_error: None,
        })
    }

    /// 浏览指定站点的一页结果（无目标匹配，按确定性评分排序）。
    pub async fn browse_site(
        &self,
        site_id: i64,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<Vec<SearchContext>, SearchError> {
        let site = self.site_or_not_found(site_id).await?;
        let parsed = self
            .indexer
            .fetch_browse(&site, keyword, mtype, cat, page)
            .await?;
        let outcome = build_site_outcome(&site, page, parsed, &self.torrent_cache, None, 0);
        Ok(outcome.contexts)
    }

    /// 测试站点连通性（GET `site.url`，识别登录跳转/登录页标记）。
    pub async fn test_site(&self, site_id: i64) -> Result<SiteTestResult, SearchError> {
        let site = self.site_or_not_found(site_id).await?;
        Ok(self.indexer.test_site(&site).await)
    }

    /// 重新识别种子缓存条目。
    ///
    /// - 提供显式 `(media_source, media_id)` 时调用 `MediaScraper::detail`
    ///   并按显式身份回填；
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
        let type_hint = if meta.media_type == "电影" || meta.media_type == "电视剧" {
            Some(meta.media_type.clone())
        } else {
            None
        };
        let data = if let Some((source, id)) = explicit {
            let source = source.trim().to_owned();
            let id = id.trim().to_owned();
            if source.is_empty() || id.is_empty() {
                return Err(SearchError::InvalidQuery(
                    "media_source and media_id must both be non-empty".to_owned(),
                ));
            }
            let mut media = self
                .scraper
                .detail(&source, &id, type_hint.as_deref())
                .await?;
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

    async fn load_sites(&self, site_ids: Option<&[i64]>) -> Result<Vec<SiteRecord>, StorageError> {
        let mut sites = self.sites.list_active().await?;
        if let Some(ids) = site_ids {
            sites.retain(|site| ids.contains(&site.id));
        }
        sites.retain(|site| site.is_active);
        sites.sort_by(|left, right| {
            left.pri
                .cmp(&right.pri)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(sites)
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
        let keyword = generate_keyword(&media, query, mtype)?;
        Ok(MediaTarget { media, keyword })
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

/// 生成站点搜索关键词：IMDb 区域用 IMDb ID；否则取标题/英文标题/原始标题，
/// 电视剧追加 `Sxx` 季号。
fn generate_keyword(
    media: &MediaInfo,
    query: &MediaSearchQuery,
    mtype: Option<&str>,
) -> Result<String, SearchError> {
    if query.area.as_deref().map(str::trim) == Some("imdbid") {
        if let Some(imdb_id) = media
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(imdb_id.to_owned());
        }
    }
    let title = [
        media.title.as_str(),
        media.en_title.as_deref().unwrap_or(""),
        media.original_title.as_deref().unwrap_or(""),
    ]
    .into_iter()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .ok_or_else(|| SearchError::InvalidQuery("media detail has no usable title".to_owned()))?;
    let is_tv =
        is_tv_type(&media.media_type) || mtype.is_some_and(is_tv_type) || query.season.is_some();
    if is_tv {
        if let Some(season) = query.season {
            return Ok(format!("{title} S{season:02}"));
        }
    }
    Ok(title.to_owned())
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

/// 解析后的媒体目标与搜索关键词。
struct MediaTarget {
    media: MediaInfo,
    keyword: String,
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
/// 首次 `next_event` 时加载站点列表（及媒体详情），随后按站点完成顺序产出
/// `Site` + `SiteResults`，全部完成后产出 `Done`。丢弃流即取消所有在途站点
/// future（无后台 `tokio::spawn` 残留）。
pub struct SearchStream {
    engine: SearchEngine,
    kind: StreamKind,
    search_id: String,
    user_id: Option<i64>,
    params: serde_json::Value,
    phase: Phase,
    target: Option<MediaTarget>,
    semaphore: Arc<Semaphore>,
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
    /// 初始化失败时流会先产出 `Start { total_sites: 0 }` 然后结束（不产出
    /// `Done`），调用方可在流结束后取走该错误。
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
                    self.initialize().await;
                }
                Phase::Running => match self.futures.next().await {
                    Some(outcome) => self.process_outcome(outcome),
                    None => {
                        let event = self.finish();
                        self.phase = Phase::Finished;
                        return Some(event);
                    }
                },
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
        let site_ids = match &self.kind {
            StreamKind::Title { site_ids, .. } => site_ids.clone(),
            StreamKind::Media { query } => query.site_ids.clone(),
        };
        let sites = match self.engine.load_sites(site_ids.as_deref()).await {
            Ok(sites) => sites,
            Err(error) => {
                self.fail_init(SearchError::from(error));
                return;
            }
        };
        self.total_sites = sites.len();
        self.pending.push_back(SearchStreamEvent::Start {
            search_id: self.search_id.clone(),
            scope: self.diagnostics.scope.clone(),
            total_sites: self.total_sites,
        });
        for site in sites {
            let job = match &self.kind {
                StreamKind::Title {
                    keyword,
                    mtype,
                    page,
                    ..
                } => SiteJob {
                    indexer: self.engine.indexer.clone(),
                    torrent_cache: self.engine.torrent_cache.clone(),
                    stats: self.engine.stats.clone(),
                    semaphore: self.semaphore.clone(),
                    site,
                    keyword: keyword.clone(),
                    mtype: mtype.clone(),
                    page: *page,
                    target: None,
                },
                StreamKind::Media { query } => {
                    let Some(target) = self.target.as_ref() else {
                        continue;
                    };
                    let mtype = query.mtype.clone().or_else(|| {
                        let value = target.media.media_type.trim();
                        (!value.is_empty()).then(|| value.to_owned())
                    });
                    SiteJob {
                        indexer: self.engine.indexer.clone(),
                        torrent_cache: self.engine.torrent_cache.clone(),
                        stats: self.engine.stats.clone(),
                        semaphore: self.semaphore.clone(),
                        site,
                        keyword: target.keyword.clone(),
                        mtype,
                        page: query.page,
                        target: Some(TargetMatchInput {
                            media: target.media.clone(),
                            season: query.season,
                            media_source: query.media_source.trim().to_owned(),
                            media_id: query.media_id.trim().to_owned(),
                            mtype: query.mtype.clone(),
                        }),
                    }
                }
            };
            self.futures.push(Box::pin(run_site(job)));
        }
        self.phase = Phase::Running;
    }

    fn fail_init(&mut self, error: SearchError) {
        self.init_error = Some(error);
        self.pending.push_back(SearchStreamEvent::Start {
            search_id: self.search_id.clone(),
            scope: self.diagnostics.scope.clone(),
            total_sites: 0,
        });
        self.phase = Phase::Finished;
    }

    fn process_outcome(&mut self, outcome: SiteOutcome) {
        self.accumulator.absorb(&outcome);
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
        let mut results = std::mem::take(&mut self.accumulator.entries);
        results.sort_by(result_order);
        if let StreamKind::Media { query } = &self.kind {
            let count = usize::try_from(query.count.max(MEDIA_DEFAULT_COUNT)).unwrap_or(usize::MAX);
            let skip = usize::try_from(query.page)
                .unwrap_or(usize::MAX)
                .saturating_mul(count);
            let before = results.len();
            results = results.into_iter().skip(skip).take(count).collect();
            let sliced = before.saturating_sub(results.len());
            if sliced > 0 {
                *self
                    .accumulator
                    .rejection
                    .entry("page_slice".to_owned())
                    .or_default() += sliced;
            }
        }
        self.diagnostics.stage_counts = SearchDiagnosticCounts {
            candidates: self.accumulator.raw_count,
            retained: results.len(),
        };
        self.diagnostics.rejection_reasons = self.accumulator.rejection_reasons();
        if let Some(user_id) = self.user_id {
            let last = SearchLastContext {
                params: self.params.clone(),
                results: results.clone(),
                diagnostics: Some(self.diagnostics.clone()),
            };
            self.engine.result_cache.store(user_id, last);
        }
        SearchStreamEvent::Done {
            search_id: self.search_id.clone(),
            results,
            diagnostics: self.diagnostics.clone(),
        }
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
                return Ok(SearchOutcome {
                    search_id,
                    results,
                    diagnostics,
                });
            }
            Some(_) => {}
            None => {
                if let Some(error) = stream.take_init_error() {
                    return Err(error);
                }
                return Err(SearchError::StreamFailed(
                    "search stream ended before a done event".to_owned(),
                ));
            }
        }
    }
}

/// 跨站点累计状态（去重、拒绝计数）。
#[derive(Default)]
struct Accumulator {
    raw_count: usize,
    entries: Vec<SearchContext>,
    index: HashMap<String, usize>,
    duplicates: usize,
    rejection: BTreeMap<String, usize>,
}

impl Accumulator {
    fn absorb(&mut self, outcome: &SiteOutcome) {
        self.raw_count = self.raw_count.saturating_add(outcome.raw_count);
        for (code, count) in &outcome.rejection_counts {
            *self.rejection.entry(code.clone()).or_default() += *count;
        }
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
                    self.index.insert(key, self.entries.len());
                    self.entries.push(context.clone());
                }
            }
        }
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
    keyword: String,
    mtype: Option<String>,
    page: u32,
    target: Option<TargetMatchInput>,
}

/// 媒体精确搜索的目标匹配输入。
struct TargetMatchInput {
    media: MediaInfo,
    season: Option<u32>,
    media_source: String,
    media_id: String,
    mtype: Option<String>,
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

/// 执行一次站点抓取：获取并发许可 → 超时钳制 → 抓取/解析 → 构建上下文。
async fn run_site(job: SiteJob) -> SiteOutcome {
    let SiteJob {
        indexer,
        torrent_cache,
        stats,
        semaphore,
        site,
        keyword,
        mtype,
        page,
        target,
    } = job;
    let permit = match semaphore.acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => {
            return error_outcome(
                &site,
                page,
                0,
                "error",
                false,
                "search concurrency limiter is closed".to_owned(),
            );
        }
    };
    let started = Instant::now();
    let timeout_secs = site
        .timeout
        .clamp(SITE_TIMEOUT_MIN_SECS, SITE_TIMEOUT_MAX_SECS);
    let timeout = Duration::from_secs(u64::try_from(timeout_secs).unwrap_or(3));
    let fetched = tokio::time::timeout(
        timeout,
        indexer.fetch_search(&site, &keyword, mtype.as_deref(), page),
    )
    .await;
    drop(permit);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    match fetched {
        Ok(Ok(parsed)) => build_site_outcome(
            &site,
            page,
            parsed,
            &torrent_cache,
            target.as_ref(),
            elapsed_ms,
        ),
        Ok(Err(error)) => {
            let outcome = if matches!(error, ClientError::CircuitOpen(_)) {
                "cooldown"
            } else {
                "error"
            };
            error_outcome(
                &site,
                page,
                elapsed_ms,
                outcome,
                outcome != "cooldown",
                error.to_string(),
            )
        }
        Err(_) => {
            // 引擎侧超时先于索引器记录统计时，由引擎补记一条失败统计。
            let _ = stats.record_outcome(&site.domain, false, elapsed_ms).await;
            error_outcome(
                &site,
                page,
                elapsed_ms,
                "error",
                true,
                format!("site request timed out after {timeout_secs}s"),
            )
        }
    }
}

fn error_outcome(
    site: &SiteRecord,
    page: u32,
    elapsed_ms: u64,
    outcome: &str,
    attempted: bool,
    message: String,
) -> SiteOutcome {
    SiteOutcome {
        site_id: site.id,
        site_name: site.name.clone(),
        page: SearchSourcePage {
            source: site_source(site),
            site_name: Some(site.name.clone()),
            page,
            can_continue: true,
            error: Some(message),
        },
        elapsed_ms,
        raw_count: 0,
        outcome: outcome.to_owned(),
        attempted,
        contexts: Vec::new(),
        rejection_counts: Vec::new(),
        warnings: vec![SearchDiagnosticWarning {
            code: format!("provider_{outcome}"),
            message: None,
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

/// 编译站点过滤正则（`site.filter`）；非法或超限时返回 `None` 并记录警告。
fn compile_site_filter(
    site: &SiteRecord,
    warnings: &mut Vec<SearchDiagnosticWarning>,
) -> Option<Regex> {
    let raw = site.filter.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.len() > SITE_FILTER_PATTERN_LIMIT {
        warnings.push(filter_warning(site));
        return None;
    }
    match RegexBuilder::new(raw)
        .size_limit(SITE_FILTER_SIZE_LIMIT)
        .dfa_size_limit(SITE_FILTER_SIZE_LIMIT)
        .build()
    {
        Ok(regex) => Some(regex),
        Err(_) => {
            warnings.push(filter_warning(site));
            None
        }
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
    let filter = compile_site_filter(site, &mut warnings);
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
                    context.media_info = Some(Box::new(target.media.clone()));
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
    let meta = context.meta_info.as_ref();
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
    let digits: String = raw.chars().filter(char::is_ascii_digit).take(4).collect();
    if digits.len() == 4 {
        digits.parse().ok()
    } else {
        None
    }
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
    static RE_IMDB: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?i)tt\d{7,10}").expect("static regex"));
    let text = format!("{title} {description}");
    RE_IMDB
        .find(&text)
        .map(|found| found.as_str().to_ascii_lowercase())
}

fn normalized_titles<'a>(titles: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for title in titles {
        let normalized = normalize_title_for_match(title);
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

fn target_titles(media: &MediaInfo) -> Vec<String> {
    normalized_titles([
        media.title.as_str(),
        media.en_title.as_deref().unwrap_or(""),
        media.original_title.as_deref().unwrap_or(""),
    ])
}

fn candidate_titles(meta: &MetaInfo) -> Vec<String> {
    normalized_titles([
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
    Partial,
    Mismatch,
    Unknown,
}

fn char_count(value: &str) -> usize {
    value.chars().count()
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

fn compare_titles(targets: &[String], candidates: &[String]) -> TitleSignal {
    if targets.is_empty() || candidates.is_empty() {
        return TitleSignal::Unknown;
    }
    let mut best = 0.0f64;
    for target in targets {
        for candidate in candidates {
            if target == candidate {
                return TitleSignal::Exact;
            }
            let (shorter, longer) = if char_count(target) <= char_count(candidate) {
                (target.as_str(), candidate.as_str())
            } else {
                (candidate.as_str(), target.as_str())
            };
            if char_count(shorter) >= 2 && longer.contains(shorter) {
                return TitleSignal::Contains;
            }
            let similarity = dice_similarity(target, candidate);
            if similarity > best {
                best = similarity;
            }
        }
    }
    if best >= 0.6 {
        TitleSignal::Similar
    } else if best >= 0.35 {
        TitleSignal::Partial
    } else {
        TitleSignal::Mismatch
    }
}

/// 判断候选是否匹配目标媒体。
fn evaluate_target(context: &SearchContext, target: &TargetMatchInput) -> TargetDecision {
    let Some(meta) = context.meta_info.as_ref() else {
        return TargetDecision::Rejected("title_mismatch");
    };
    let media = &target.media;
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
            .as_ref()
            .and_then(|torrent| torrent.title.as_deref())
            .unwrap_or("");
        let description = context
            .torrent_info
            .as_ref()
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

    if let (Some(target_year), Some(candidate_year)) = (
        media.year.as_deref().and_then(parse_year),
        parse_year(&meta.year),
    ) {
        // 电影 ±1 年；电视剧同样允许 ±1 年的首播年份偏差。
        if (target_year - candidate_year).abs() > 1 {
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
            TitleSignal::Partial => "title_partial",
            TitleSignal::Unknown => "title_unknown",
            TitleSignal::Mismatch => "title_mismatch",
        }
    };
    let strong = imdb_exact
        || matches!(
            title_signal,
            TitleSignal::Exact | TitleSignal::Contains | TitleSignal::Similar
        );
    // 识别器只把带季集信号的标题判为电视剧，电影候选的 media_type 常为
    // 「未知」；类型未知不降级，只有明确的类型冲突才在上方被拒绝。
    let candidate = !strong || (is_tv && target.season.is_some() && season_unknown);
    let status = if candidate { "candidate" } else { "matched" };
    TargetDecision::Accepted { status, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_type_groups_are_normalized() {
        assert_eq!(media_type_group("电影"), Some(0));
        assert_eq!(media_type_group("Movie"), Some(0));
        assert_eq!(media_type_group("电视剧"), Some(1));
        assert_eq!(media_type_group("TV"), Some(1));
        assert_eq!(media_type_group("未知"), None);
    }

    #[test]
    fn year_parsing_takes_first_four_digits() {
        assert_eq!(parse_year("2024-05-01"), Some(2024));
        assert_eq!(parse_year("2024"), Some(2024));
        assert_eq!(parse_year("24"), None);
        assert_eq!(parse_year(""), None);
    }

    #[test]
    fn title_comparison_signals() {
        assert_eq!(
            compare_titles(&["thematrix".to_owned()], &["thematrix".to_owned()]),
            TitleSignal::Exact
        );
        assert_eq!(
            compare_titles(&["thematrix".to_owned()], &["thematrix1999".to_owned()]),
            TitleSignal::Contains
        );
        assert_eq!(
            compare_titles(
                &["thematrix".to_owned()],
                &["completelydifferent".to_owned()]
            ),
            TitleSignal::Mismatch
        );
        assert_eq!(
            compare_titles(&[], &["anything".to_owned()]),
            TitleSignal::Unknown
        );
    }

    #[test]
    fn dice_similarity_is_deterministic() {
        let a = dice_similarity("thematrix", "thematrix");
        assert!((a - 1.0).abs() < f64::EPSILON);
        let b = dice_similarity("thematrix", "thematrixreloaded");
        assert!(b > 0.0 && b < 1.0);
        assert_eq!(dice_similarity("ab", "ba"), dice_similarity("ba", "ab"));
    }

    #[test]
    fn search_error_maps_from_storage_and_client() {
        let error: SearchError = SearchError::InvalidQuery("bad".to_owned());
        assert!(error.to_string().contains("invalid query"));
        let from_client = SearchError::from(ClientError::NoProvider);
        assert!(matches!(from_client, SearchError::Client(_)));
    }
}
