use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use moka::future::Cache;
use omni_core::MediaType;
use omni_storage::MetadataCacheRepo;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::douban::{DoubanClient, DoubanConfig, is_tv_type_hint, validate_douban_id};
use crate::error::ClientError;
use crate::http::{DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY, HttpClient};
use crate::model::{EpisodeInfo, MediaInfo, RecognizeContext, SearchPage, SeasonInfo};
use crate::negative_cache::{DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES, NegativeCache, NegativeCacheKind};
use crate::redact::sanitize_for_log;
use crate::singleflight::{SingleFlight, SingleFlightError};
use crate::tmdb::{TmdbClient, TmdbConfig};

const CACHE_KEY_VERSION: &str = "v3";
const SOURCE_TMDB: &str = "tmdb";
const SOURCE_DOUBAN: &str = "douban";
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// L1 默认字节上限（1 MiB；字节 weigher 严格计量，为 release RSS ≤ 20 MB 留出余量）。
pub const DEFAULT_L1_MAX_BYTES: u64 = 1024 * 1024;
/// L1/L2 单条缓存负载默认字节上限（512 KiB）。
pub const DEFAULT_L1_MAX_ENTRY_BYTES: usize = 512 * 1024;
const DEFAULT_L2_MAX_ENTRIES: usize = 256;
/// 每个 L1 条目的固定开销（键/值之外的近似结构体与指针成本）。
const L1_ENTRY_OVERHEAD_BYTES: usize = 64;
const RECOGNIZE_SEARCH_COUNT: u32 = 8;

/// 允许访问的媒体数据源集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaSources {
    /// 是否允许访问 TMDB。
    pub tmdb: bool,
    /// 是否允许访问豆瓣。
    pub douban: bool,
}

impl Default for MediaSources {
    fn default() -> Self {
        Self::all()
    }
}

impl MediaSources {
    /// 同时允许 TMDB 与豆瓣。
    #[must_use]
    pub const fn all() -> Self {
        Self {
            tmdb: true,
            douban: true,
        }
    }

    /// 仅允许 TMDB。
    #[must_use]
    pub const fn tmdb_only() -> Self {
        Self {
            tmdb: true,
            douban: false,
        }
    }

    /// 仅允许豆瓣。
    #[must_use]
    pub const fn douban_only() -> Self {
        Self {
            tmdb: false,
            douban: true,
        }
    }

    /// 是否没有选择任何数据源。
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.tmdb && !self.douban
    }

    /// 缓存键中区分数据源选择过滤的标记（选中集合不同 → 缓存键不同）。
    pub(crate) const fn cache_token(&self) -> &'static str {
        match (self.tmdb, self.douban) {
            (true, true) => "all",
            (true, false) => "tmdb",
            (false, true) => "douban",
            (false, false) => "none",
        }
    }
}

/// 媒体刮削器配置。
#[derive(Clone)]
pub struct ScraperConfig {
    /// TMDB 配置；`None` 表示未配置（不访问 TMDB）。
    pub tmdb: Option<TmdbConfig>,
    /// 豆瓣配置（`enabled == false` 时视为未配置）。
    pub douban: DoubanConfig,
    /// 缓存 TTL（L1 与 L2 共用，默认 24 小时）。
    pub cache_ttl: Duration,
    /// L1 内存缓存的字节容量上限（默认 1 MiB，按 weigher 权重计）。
    pub l1_max_bytes: u64,
    /// 单条缓存负载的最大字节数（默认 512 KiB）；超过时不写入 L1/L2。
    pub l1_max_entry_bytes: usize,
    /// L2 SQLite 缓存条目软上限（默认 256）。
    pub l2_max_entries: usize,
}

impl std::fmt::Debug for ScraperConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScraperConfig")
            .field("tmdb", &self.tmdb)
            .field("douban", &self.douban)
            .field("cache_ttl", &self.cache_ttl)
            .field("l1_max_bytes", &self.l1_max_bytes)
            .field("l1_max_entry_bytes", &self.l1_max_entry_bytes)
            .field("l2_max_entries", &self.l2_max_entries)
            .finish()
    }
}

impl Default for ScraperConfig {
    fn default() -> Self {
        Self {
            tmdb: None,
            douban: DoubanConfig::default(),
            cache_ttl: DEFAULT_CACHE_TTL,
            l1_max_bytes: DEFAULT_L1_MAX_BYTES,
            l1_max_entry_bytes: DEFAULT_L1_MAX_ENTRY_BYTES,
            l2_max_entries: DEFAULT_L2_MAX_ENTRIES,
        }
    }
}

struct ScraperState {
    config: ScraperConfig,
    http: HttpClient,
    tmdb: Option<TmdbClient>,
    douban: Option<DoubanClient>,
}

impl ScraperState {
    /// 使用注入的共享传输层构建状态；绝不自行构造 [`HttpClient`]。
    fn build(config: ScraperConfig, http: HttpClient) -> Result<Self, ClientError> {
        if let Some(tmdb_config) = &config.tmdb {
            crate::http::validate_base_url(&tmdb_config.base_url)?;
        }
        if config.douban.enabled {
            crate::http::validate_base_url(&config.douban.base_url)?;
        }
        let tmdb = match &config.tmdb {
            Some(tmdb_config) if tmdb_config.has_credentials() => {
                Some(TmdbClient::with_http(tmdb_config.clone(), http.clone())?)
            }
            _ => None,
        };
        let douban = if config.douban.enabled {
            Some(DoubanClient::with_http(
                config.douban.clone(),
                http.clone(),
            )?)
        } else {
            None
        };
        Ok(Self {
            config,
            http,
            tmdb,
            douban,
        })
    }
}

/// L1 缓存条目：负载 + 绝对过期时刻。
///
/// 仅靠 moka 的全局 TTL 无法表达“从 L2 命中时只继承剩余寿命”，因此把绝对
/// 过期时间随值保存，读取时显式判断，避免 L2→L1 回填把剩余 TTL 重置为完整 TTL。
#[derive(Clone, Debug)]
struct L1Entry {
    payload: String,
    expires_at: Instant,
}

impl L1Entry {
    fn new(payload: String, ttl: Duration) -> Self {
        let now = Instant::now();
        let expires_at = now
            .checked_add(ttl)
            .unwrap_or_else(|| now + Duration::from_secs(10 * 365 * 24 * 60 * 60));
        Self {
            payload,
            expires_at,
        }
    }

    /// 按 L2 的绝对过期时间（unix 秒）计算实际剩余寿命，保留亚秒精度。
    fn with_remaining(payload: String, expires_at_unix_seconds: i64) -> Option<Self> {
        let expires_at_unix = u64::try_from(expires_at_unix_seconds).ok()?;
        let expiry = UNIX_EPOCH.checked_add(Duration::from_secs(expires_at_unix))?;
        let remaining = expiry.duration_since(SystemTime::now()).ok()?;
        if remaining.is_zero() {
            return None;
        }
        Instant::now()
            .checked_add(remaining)
            .map(|expires_at| Self {
                payload,
                expires_at,
            })
    }

    fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }
}

struct ScraperRuntime {
    state: ScraperState,
    l1: Arc<Cache<String, L1Entry>>,
    generation: u64,
    /// 与 L1 同代切换：`install_prepared` 清空/替换它，旧代 flight 不得写入。
    negative: NegativeCache,
}

struct ScraperInner {
    runtime: RwLock<ScraperRuntime>,
    repo: MetadataCacheRepo,
    flights: SingleFlight<String, Arc<String>>,
}

impl ScraperInner {
    /// 仅当调用方捕获的 generation 仍是当前代时才返回 L1 句柄。
    ///
    /// 旧的在途 flight 完成后 generation 已变化，不得写入新一代 L1。
    fn l1_for_generation(&self, generation: u64) -> Option<Arc<Cache<String, L1Entry>>> {
        let runtime = self.runtime.read().unwrap_or_else(PoisonError::into_inner);
        (runtime.generation == generation).then(|| Arc::clone(&runtime.l1))
    }

    /// 当前配置代是否仍与调用方捕获的一致；旧 leader 不得再写 L2。
    fn is_generation_current(&self, generation: u64) -> bool {
        self.runtime
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
            == generation
    }

    /// 仅当 generation 仍为当前代时写入负缓存，避免旧代 flight 污染新配置。
    fn record_negative(&self, cache_key: &str, kind: NegativeCacheKind, generation: u64) {
        let mut runtime = self.runtime.write().unwrap_or_else(PoisonError::into_inner);
        if runtime.generation == generation {
            runtime.negative.insert(cache_key, kind);
        }
    }

    /// 仅当 generation 仍为当前代时清除单个负缓存键（成功且非空时调用）。
    fn clear_negative_if_current(&self, cache_key: &str, generation: u64) {
        let mut runtime = self.runtime.write().unwrap_or_else(PoisonError::into_inner);
        if runtime.generation == generation {
            runtime.negative.remove(cache_key);
        }
    }
}

/// 已预构建并通过校验的候选刮削器状态。
///
/// 由 [`MediaScraper::prepare_update`] 产生，交给
/// [`MediaScraper::install_prepared`] 不可失败地原子安装。
pub struct PreparedScraperUpdate {
    state: ScraperState,
}

impl std::fmt::Debug for PreparedScraperUpdate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedScraperUpdate")
            .field("config", &self.state.config)
            .finish_non_exhaustive()
    }
}

/// 多源元数据刮削器。
///
/// 读取路径：L1（moka，字节容量 + TTL 有界）→ L2（SQLite，
/// `MetadataCacheRepo`）→ `SingleFlight` 合并 → 数据源（熔断器 + 信号量限制
/// 的 HTTP）→ 仅由 leader 回写 L1/L2。L2 读失败只记日志并继续网络路径。
/// `MediaScraper` 可克隆并在线 [`MediaScraper::update_config`] 热更新配置
/// （状态与 L1 在同一把锁下原子切换）；生产路径通过
/// [`MediaScraper::with_http_client`] 注入全进程唯一的共享 [`HttpClient`]。
#[derive(Clone)]
pub struct MediaScraper {
    inner: Arc<ScraperInner>,
}

impl MediaScraper {
    /// 创建刮削器（独立使用/测试便捷构造器）：内部创建独立 [`HttpClient`]。
    ///
    /// 服务端生产路径必须使用 [`MediaScraper::with_http_client`] 注入唯一共享实例。
    pub fn new(config: ScraperConfig, repo: MetadataCacheRepo) -> Result<Self, ClientError> {
        let http = HttpClient::new(DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY)?;
        Self::with_http_client(config, repo, http)
    }

    /// 使用调用方注入的共享 [`HttpClient`] 创建刮削器。
    ///
    /// 刮削器永不自行构造传输层：配置热更新只重建 `TmdbClient` / `DoubanClient`，
    /// 共享连接池、并发信号量与站点/下载器/媒体服务器控制状态保持原实例。
    pub fn with_http_client(
        config: ScraperConfig,
        repo: MetadataCacheRepo,
        http: HttpClient,
    ) -> Result<Self, ClientError> {
        let state = ScraperState::build(config, http)?;
        let l1 = Arc::new(build_l1(&state.config));
        Ok(Self {
            inner: Arc::new(ScraperInner {
                runtime: RwLock::new(ScraperRuntime {
                    state,
                    l1,
                    generation: 0,
                    negative: NegativeCache::new(DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES),
                }),
                repo,
                flights: SingleFlight::new(),
            }),
        })
    }

    /// 第一阶段：基于当前共享 [`HttpClient`] 预构建并校验候选配置。
    ///
    /// 校验/构建失败（例如 base_url 非法）直接返回错误，绝不吞掉；调用方可在
    /// 写库前调用，成功后用 [`MediaScraper::install_prepared`] 不可失败地安装。
    pub fn prepare_update(
        &self,
        config: ScraperConfig,
    ) -> Result<PreparedScraperUpdate, ClientError> {
        let http = self.http_client();
        Ok(PreparedScraperUpdate {
            state: ScraperState::build(config, http)?,
        })
    }

    /// 第二阶段：不可失败地原子替换为已预构建状态。
    ///
    /// 有效配置与当前完全一致时保留现有 L1 与 generation（不递增 generation、
    /// 不重建 L1），但负缓存仍会清空；否则在写锁内一次性替换
    /// `(state, l1, generation, negative)`：TMDB 的 key/token/
    /// base_url/language、豆瓣的 base_url/enabled 或 L1 字节/TTL 上限变化时重建
    /// L1，其它变化保留现有 L1；generation 自增使旧在途 flight 无法写入新 L1。
    /// 新 `TmdbClient`/`DoubanClient` 自然重置各自熔断器，共享 `HttpClient`
    /// 连接池与站点/下载器/媒体服务器控制状态完全保留。
    pub fn install_prepared(&self, prepared: PreparedScraperUpdate) {
        let mut runtime = self
            .inner
            .runtime
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if configs_effectively_equal(&runtime.state.config, &prepared.state.config) {
            runtime.negative.clear();
            return;
        }
        let rebuild = l1_should_rebuild(&runtime.state.config, &prepared.state.config);
        let generation = runtime.generation.wrapping_add(1);
        let l1 = if rebuild {
            Arc::new(build_l1(&prepared.state.config))
        } else {
            Arc::clone(&runtime.l1)
        };
        *runtime = ScraperRuntime {
            state: prepared.state,
            l1,
            generation,
            negative: NegativeCache::new(DEFAULT_NEGATIVE_CACHE_MAX_ENTRIES),
        };
    }

    /// 热更新配置（API key / base_url / 数据源开关 / 缓存参数）。
    ///
    /// 新配置无法构建时（例如 base_url 非法）记录日志并保留旧配置；成功路径
    /// 等价于 [`MediaScraper::prepare_update`] + [`MediaScraper::install_prepared`]。
    pub fn update_config(&self, config: ScraperConfig) {
        match self.prepare_update(config) {
            Ok(prepared) => self.install_prepared(prepared),
            Err(error) => {
                eprintln!("omni-clients: scraper config update rejected: {error}");
            }
        }
    }

    /// 清空负缓存；之后的同一查询会立即重新请求上游（不影响正缓存 L1/L2）。
    ///
    /// 递增 generation，确保清空前已发起的在途请求失败后不会把旧负结果写回。
    pub fn clear_negative_cache(&self) {
        let mut runtime = self
            .inner
            .runtime
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        runtime.negative.clear();
        runtime.generation = runtime.generation.wrapping_add(1);
    }

    /// 失效单个缓存键对应的负缓存条目（递增 generation 防止在途旧结果回填）。
    pub fn invalidate_negative_cache(&self, cache_key: &str) {
        let mut runtime = self
            .inner
            .runtime
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        runtime.negative.remove(cache_key);
        runtime.generation = runtime.generation.wrapping_add(1);
    }

    /// 当前负缓存条目数（测试/观测用）。
    #[must_use]
    pub fn negative_cache_len(&self) -> usize {
        self.runtime_read().negative.len()
    }

    /// 共享底层 [`HttpClient`]（站点搜索等子系统复用同一连接池与 TLS 配置）。
    #[must_use]
    pub fn http_client(&self) -> HttpClient {
        self.runtime_read().state.http.clone()
    }

    /// 是否配置了可用的 TMDB 数据源。
    #[must_use]
    pub fn has_tmdb(&self) -> bool {
        self.runtime_read().state.tmdb.is_some()
    }

    /// 是否配置了可用的豆瓣数据源。
    #[must_use]
    pub fn has_douban(&self) -> bool {
        self.runtime_read().state.douban.is_some()
    }

    /// 搜索媒体（允许全部数据源；等价于 `sources = MediaSources::all()`）。
    ///
    /// 优先 TMDB（按类型提示选择 movie/tv/multi）；TMDB 未配置、失败或无结果
    /// 时回退豆瓣。结果按 `count` 截断，`page` 从 1 开始。所有数据源都不可用
    /// 或失败时返回错误。
    pub async fn search(
        &self,
        title: &str,
        type_name: Option<&str>,
        page: u32,
        count: u32,
    ) -> Result<SearchPage, ClientError> {
        self.search_with_sources(title, type_name, page, count, MediaSources::all())
            .await
    }

    /// 按显式数据源选择搜索媒体。
    ///
    /// 严格过滤：未选中的数据源不会被调用（包括降级路径）；选中但未配置/
    /// 已禁用的数据源视作不可用，若没有任何可用数据源则返回
    /// [`ClientError::NoProvider`]；选中的多个数据源都实际失败时返回
    /// [`ClientError::ProvidersFailed`]。缓存键包含数据源选择标记。
    pub async fn search_with_sources(
        &self,
        title: &str,
        type_name: Option<&str>,
        page: u32,
        count: u32,
        sources: MediaSources,
    ) -> Result<SearchPage, ClientError> {
        let title = title.trim();
        let page = page.max(1);
        let count = count.max(1);
        if title.is_empty() {
            return Ok(SearchPage {
                page,
                ..SearchPage::default()
            });
        }
        let kind = SearchKind::from_hint(type_name);
        let tmdb = if sources.tmdb {
            self.tmdb_client()
        } else {
            None
        };
        let douban = if sources.douban {
            self.douban_client()
        } else {
            None
        };
        if tmdb.is_none() && douban.is_none() {
            return Err(ClientError::NoProvider);
        }
        let sources_token = sources.cache_token();

        let mut tmdb_error: Option<ClientError> = None;
        let mut tmdb_empty: Option<SearchPage> = None;
        let mut douban_error: Option<ClientError> = None;

        if let Some(client) = tmdb {
            let op = match kind {
                SearchKind::Any => "search_multi",
                SearchKind::Movie => "search_movie",
                SearchKind::Tv => "search_tv",
            };
            let key = format!(
                "{CACHE_KEY_VERSION}:{SOURCE_TMDB}:{op}:sources={sources_token}:lang={}:cred={}:q={title}:page={page}:base={:016x}",
                client.language().trim(),
                client.credential_fingerprint(),
                fingerprint(client.base_url())
            );
            let query = title.to_owned();
            let loader_client = client.clone();
            let result = self
                .cached::<SearchPage, _, _>(&key, SOURCE_TMDB, move || async move {
                    match kind {
                        SearchKind::Movie => loader_client.search_movie(&query, page).await,
                        SearchKind::Tv => loader_client.search_tv(&query, page).await,
                        SearchKind::Any => loader_client.search_multi(&query, page).await,
                    }
                })
                .await;
            match result {
                Ok(mut found) => {
                    filter_search_kind(&mut found.results, kind);
                    found.results.truncate(count as usize);
                    if !found.results.is_empty() {
                        return Ok(found);
                    }
                    tmdb_empty = Some(found);
                }
                Err(error) => tmdb_error = Some(error),
            }
        }

        if let Some(client) = douban {
            let start = page.saturating_sub(1).saturating_mul(count);
            let key = format!(
                "{CACHE_KEY_VERSION}:{SOURCE_DOUBAN}:search:kind={}:sources={sources_token}:q={title}:page={page}:count={count}:base={:016x}",
                kind.cache_token(),
                fingerprint(client.base_url())
            );
            let query = title.to_owned();
            let result = self
                .cached::<SearchPage, _, _>(&key, SOURCE_DOUBAN, move || async move {
                    client.search_movie(&query, start, count).await
                })
                .await;
            match result {
                Ok(mut found) => {
                    filter_search_kind(&mut found.results, kind);
                    found.results.truncate(count as usize);
                    if !found.results.is_empty() {
                        return Ok(found);
                    }
                    if let Some(empty) = tmdb_empty.take() {
                        return Ok(empty);
                    }
                    return Ok(found);
                }
                Err(error) => douban_error = Some(error),
            }
        }

        if let Some(empty) = tmdb_empty {
            return Ok(empty);
        }
        match (tmdb_error, douban_error) {
            (Some(tmdb_error), Some(douban_error)) => Err(ClientError::ProvidersFailed(format!(
                "tmdb: {tmdb_error}; douban: {douban_error}"
            ))),
            (Some(error), None) | (None, Some(error)) => Err(error),
            (None, None) => Err(ClientError::NoProvider),
        }
    }

    /// 按数据源与 ID 取媒体详情。
    ///
    /// `source` 支持 `tmdb` / `themoviedb` / `douban`；TMDB ID 必须为数字。
    pub async fn detail(
        &self,
        source: &str,
        id: &str,
        type_name: Option<&str>,
    ) -> Result<MediaInfo, ClientError> {
        self.detail_with_sources_token(source, id, type_name, MediaSources::all().cache_token())
            .await
    }

    async fn detail_with_sources_token(
        &self,
        source: &str,
        id: &str,
        type_name: Option<&str>,
        sources_token: &str,
    ) -> Result<MediaInfo, ClientError> {
        match source.trim().to_ascii_lowercase().as_str() {
            "tmdb" | "themoviedb" => self.tmdb_detail(id, type_name, sources_token).await,
            "douban" => {
                self.douban_detail_with_token(id, type_name, sources_token)
                    .await
            }
            other => Err(ClientError::Config(format!(
                "unsupported media source: {other}"
            ))),
        }
    }

    /// TMDB 剧集季列表（走 `tv_detail` 缓存）。
    pub async fn tmdb_seasons(&self, tmdb_id: u64) -> Result<Vec<SeasonInfo>, ClientError> {
        let Some(client) = self.tmdb_client() else {
            return Err(ClientError::NoProvider);
        };
        let info = self
            .cached_tmdb_detail(&client, tmdb_id, true, MediaSources::all().cache_token())
            .await?;
        Ok(info.seasons)
    }

    /// TMDB 单季分集列表。
    pub async fn tmdb_season_episodes(
        &self,
        tmdb_id: u64,
        season: u32,
    ) -> Result<Vec<EpisodeInfo>, ClientError> {
        let Some(client) = self.tmdb_client() else {
            return Err(ClientError::NoProvider);
        };
        let key = format!(
            "{CACHE_KEY_VERSION}:{SOURCE_TMDB}:tv_season_detail:lang={}:cred={}:id={tmdb_id}:season={season}:base={:016x}",
            client.language().trim(),
            client.credential_fingerprint(),
            fingerprint(client.base_url())
        );
        let loader_client = client.clone();
        let detail = self
            .cached::<SeasonInfo, _, _>(&key, SOURCE_TMDB, move || async move {
                loader_client.tv_season_detail(tmdb_id, season).await
            })
            .await?;
        Ok(detail.episodes)
    }

    /// 豆瓣详情（带电影/剧集回退，走缓存；等价于 `sources = all` 的键）。
    pub async fn douban_detail(
        &self,
        id: &str,
        type_name: Option<&str>,
    ) -> Result<MediaInfo, ClientError> {
        self.douban_detail_with_token(id, type_name, MediaSources::all().cache_token())
            .await
    }

    async fn douban_detail_with_token(
        &self,
        id: &str,
        type_name: Option<&str>,
        sources_token: &str,
    ) -> Result<MediaInfo, ClientError> {
        let Some(client) = self.douban_client() else {
            return Err(ClientError::NoProvider);
        };
        let id = validate_douban_id(id)?;
        let hint = if is_tv_type_hint(type_name) {
            "tv"
        } else if SearchKind::from_hint(type_name) == SearchKind::Movie {
            "movie"
        } else {
            "auto"
        };
        let key = format!(
            "{CACHE_KEY_VERSION}:{SOURCE_DOUBAN}:detail:sources={sources_token}:id={id}:type={hint}:base={:016x}",
            fingerprint(client.base_url())
        );
        let id_owned = id.to_owned();
        let type_owned = type_name.map(str::to_owned);
        self.cached::<MediaInfo, _, _>(&key, SOURCE_DOUBAN, move || async move {
            client.detail(&id_owned, type_owned.as_deref()).await
        })
        .await
    }

    /// 用本地识别结果刮削媒体信息（允许全部数据源）。
    ///
    /// 等价于 `recognize_media_with_sources(meta, MediaSources::all())`。
    pub async fn recognize_media(
        &self,
        meta: &omni_meta::MetaInfo,
    ) -> Result<Option<MediaInfo>, ClientError> {
        self.recognize_media_with_sources(meta, MediaSources::all())
            .await
    }

    /// 按显式数据源选择，用本地识别结果刮削媒体信息（最佳努力）。
    ///
    /// - 只有被选中且已配置的数据源会被访问；`meta.media_source` /
    ///   `meta.media_id` 指向未选中或不可用的数据源时跳过详情，改用选中的
    ///   数据源按 `meta.name`（或 `meta.title`）+ 类型 + 年份搜索；
    /// - 显式选择（非 `MediaSources::all()`）但没有任何选中的数据源可用时
    ///   返回 [`ClientError::NoProvider`]（供服务端映射为 503）；
    /// - 默认 `MediaSources::all()` 且没有任何数据源配置时返回 `Ok(None)`，
    ///   保证纯本地识别不失败、不触网；
    /// - 已配置数据源的网络/解析失败仍返回 `Ok(None)`（不使本地识别失败）。
    pub async fn recognize_media_with_sources(
        &self,
        meta: &omni_meta::MetaInfo,
        sources: MediaSources,
    ) -> Result<Option<MediaInfo>, ClientError> {
        let tmdb_available = sources.tmdb && self.has_tmdb();
        let douban_available = sources.douban && self.has_douban();
        if !tmdb_available && !douban_available {
            if sources == MediaSources::all() {
                return Ok(None);
            }
            return Err(ClientError::NoProvider);
        }
        let type_hint = meta_type_hint(meta);
        let kind = SearchKind::from_hint(type_hint);
        let sources_token = sources.cache_token();
        let source = meta
            .media_source
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let id = meta
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let (Some(source), Some(id)) = (source, id) {
            let allowed = match source.to_ascii_lowercase().as_str() {
                "tmdb" | "themoviedb" => tmdb_available,
                "douban" => douban_available,
                _ => false,
            };
            if allowed {
                if let Ok(info) = self
                    .detail_with_sources_token(source, id, type_hint, sources_token)
                    .await
                {
                    if !info.title.trim().is_empty() {
                        return Ok(Some(info));
                    }
                }
            }
        }

        let query = recognition_query(meta);
        if query.is_empty() {
            return Ok(None);
        }
        match self
            .search_with_sources(&query, type_hint, 1, RECOGNIZE_SEARCH_COUNT, sources)
            .await
        {
            Ok(page) => Ok(select_best_match(page.results, meta, kind)),
            Err(_) => Ok(None),
        }
    }

    /// 识别标题并做最佳努力刮削：`meta_info` 始终存在，无可用数据源时
    /// `media_info` 为 `None`。
    pub async fn recognize_title(
        &self,
        title: &str,
        subtitle: &str,
    ) -> Result<RecognizeContext, ClientError> {
        let rules = omni_meta::CustomWordRules::empty();
        let meta_info = omni_meta::recognize_title(title, subtitle, &rules);
        let media_info = self.recognize_media(&meta_info).await.unwrap_or(None);
        Ok(RecognizeContext {
            meta_info,
            media_info,
        })
    }

    /// 识别文件路径并做最佳努力刮削。
    pub async fn recognize_path(&self, path: &str) -> Result<RecognizeContext, ClientError> {
        let rules = omni_meta::CustomWordRules::empty();
        let meta_info = omni_meta::recognize_path(path, &rules);
        let media_info = self.recognize_media(&meta_info).await.unwrap_or(None);
        Ok(RecognizeContext {
            meta_info,
            media_info,
        })
    }

    async fn tmdb_detail(
        &self,
        id: &str,
        type_name: Option<&str>,
        sources_token: &str,
    ) -> Result<MediaInfo, ClientError> {
        let Some(client) = self.tmdb_client() else {
            return Err(ClientError::NoProvider);
        };
        let tmdb_id: u64 = id
            .trim()
            .parse()
            .map_err(|_| ClientError::Config(format!("invalid tmdb id: {id}")))?;
        match SearchKind::from_hint(type_name) {
            SearchKind::Movie => {
                self.cached_tmdb_detail(&client, tmdb_id, false, sources_token)
                    .await
            }
            SearchKind::Tv => {
                self.cached_tmdb_detail(&client, tmdb_id, true, sources_token)
                    .await
            }
            SearchKind::Any => match self
                .cached_tmdb_detail(&client, tmdb_id, false, sources_token)
                .await
            {
                Ok(info) if !info.title.trim().is_empty() => Ok(info),
                Ok(empty) => match self
                    .cached_tmdb_detail(&client, tmdb_id, true, sources_token)
                    .await
                {
                    Ok(info) if !info.title.trim().is_empty() => Ok(info),
                    Ok(_) => Ok(empty),
                    Err(error) if error.is_not_found() => Ok(empty),
                    Err(error) => Err(error),
                },
                Err(error) if error.is_not_found() => {
                    match self
                        .cached_tmdb_detail(&client, tmdb_id, true, sources_token)
                        .await
                    {
                        Ok(info) => Ok(info),
                        Err(fallback_error) if fallback_error.is_not_found() => Err(error),
                        Err(fallback_error) => Err(fallback_error),
                    }
                }
                Err(error) => Err(error),
            },
        }
    }

    async fn cached_tmdb_detail(
        &self,
        client: &TmdbClient,
        tmdb_id: u64,
        tv: bool,
        sources_token: &str,
    ) -> Result<MediaInfo, ClientError> {
        let op = if tv { "tv_detail" } else { "movie_detail" };
        let key = format!(
            "{CACHE_KEY_VERSION}:{SOURCE_TMDB}:{op}:sources={sources_token}:lang={}:cred={}:id={tmdb_id}:base={:016x}",
            client.language().trim(),
            client.credential_fingerprint(),
            fingerprint(client.base_url())
        );
        let loader_client = client.clone();
        self.cached::<MediaInfo, _, _>(&key, SOURCE_TMDB, move || async move {
            if tv {
                loader_client.tv_detail(tmdb_id).await
            } else {
                loader_client.movie_detail(tmdb_id).await
            }
        })
        .await
    }

    fn tmdb_client(&self) -> Option<TmdbClient> {
        self.runtime_read().state.tmdb.clone()
    }

    fn douban_client(&self) -> Option<DoubanClient> {
        self.runtime_read().state.douban.clone()
    }

    fn runtime_read(&self) -> std::sync::RwLockReadGuard<'_, ScraperRuntime> {
        self.inner
            .runtime
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// 读取 → 回写 L1/L2 → 仅 leader 写缓存 的统一缓存路径。
    ///
    /// 所有调用方先查 L1，再查 L2（命中回填 L1）；仍未命中才查负缓存（命中直接
    /// 返回等价的 `NotFound` / `Status 503`，不进入 SingleFlight 也不访问上游）。
    /// 只有执行 loader 的 leader 在 loader 内写 L2 与 L1（受 generation 保护），
    /// 等待者只消费 leader 返回的 `Arc<String>` 负载并反序列化，不写缓存。
    /// 序列化负载超过 `l1_max_entry_bytes` 时不写 L1/L2，但仍返回给调用方。
    /// loader 成功但结果为空时只写 `NotFound` 负缓存、不写正缓存；loader 失败时
    /// 仅对 `NotFound` 与暂时性错误写负缓存（`Config`/`Serialization` 不缓存）。
    async fn cached<T, F, Fut>(
        &self,
        cache_key: &str,
        provider: &str,
        loader: F,
    ) -> Result<T, ClientError>
    where
        T: Serialize + DeserializeOwned + Send + 'static + CacheValue,
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<T, ClientError>> + Send,
    {
        let (l1, generation, ttl, max_entries, max_entry_bytes) = {
            let runtime = self.runtime_read();
            (
                Arc::clone(&runtime.l1),
                runtime.generation,
                runtime.state.config.cache_ttl,
                runtime.state.config.l2_max_entries,
                runtime.state.config.l1_max_entry_bytes,
            )
        };
        let l1_key = cache_key.to_owned();
        if let Some(entry) = l1.get(&l1_key).await {
            if entry.is_expired() {
                l1.invalidate(&l1_key).await;
            } else {
                match serde_json::from_str::<T>(&entry.payload) {
                    Ok(value) => return Ok(value),
                    Err(error) => {
                        eprintln!(
                            "omni-clients: dropping undecodable L1 cache entry {}: {error}",
                            sanitize_for_log(cache_key)
                        );
                        l1.invalidate(&l1_key).await;
                    }
                }
            }
        }

        match self.inner.repo.get(cache_key).await {
            Ok(Some((payload, expires_at))) => {
                let remaining_seconds = expires_at.saturating_sub(unix_now_seconds());
                if remaining_seconds > 0 {
                    match serde_json::from_str::<T>(&payload) {
                        Ok(value) => {
                            if payload.len() <= max_entry_bytes {
                                if let Some(entry) = L1Entry::with_remaining(payload, expires_at) {
                                    l1.insert(l1_key.clone(), entry).await;
                                }
                            }
                            return Ok(value);
                        }
                        Err(error) => {
                            eprintln!(
                                "omni-clients: ignoring undecodable L2 cache entry {}: {error}",
                                sanitize_for_log(cache_key)
                            );
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!(
                    "omni-clients: L2 cache read failed for {}: {error}",
                    sanitize_for_log(cache_key)
                );
            }
        }

        // 正缓存 L1/L2 均未命中后才查负缓存；命中时不再进入 SingleFlight 或访问上游。
        let negative = {
            let mut runtime = self
                .inner
                .runtime
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            runtime.negative.get(cache_key)
        };
        if let Some(kind) = negative {
            return Err(negative_cache_error(kind));
        }

        let repo = self.inner.repo.clone();
        let inner = Arc::clone(&self.inner);
        let flight_key = cache_key.to_owned();
        let loader_key = cache_key.to_owned();
        let provider_name = provider.to_owned();
        let payload = self
            .inner
            .flights
            .run(flight_key, move || async move {
                let value = match loader().await {
                    Ok(value) => value,
                    Err(error) => {
                        // 仅 leader 执行到这里：负缓存写入后，等待者复用同一错误结果。
                        if let Some(kind) = negative_kind_for_error(&error) {
                            inner.record_negative(&loader_key, kind, generation);
                        }
                        return Err(error);
                    }
                };
                let empty = value.is_empty_result();
                let payload = Arc::new(serde_json::to_string(&value).map_err(|error| {
                    ClientError::Serialization(format!(
                        "serialize {provider_name} cache payload: {error}"
                    ))
                })?);
                if empty {
                    // 空结果等价于“未找到”：只写 NotFound 负缓存，绝不写正缓存。
                    inner.record_negative(&loader_key, NegativeCacheKind::NotFound, generation);
                } else {
                    // 成功拿到非空结果：清除可能残留的负缓存键，再写正缓存。
                    inner.clear_negative_if_current(&loader_key, generation);
                    if payload.len() <= max_entry_bytes && inner.is_generation_current(generation) {
                        if let Err(error) = repo
                            .put_with_limit(&loader_key, payload.as_str(), ttl, max_entries)
                            .await
                        {
                            eprintln!(
                                "omni-clients: L2 cache write failed for {}: {error}",
                                sanitize_for_log(&loader_key)
                            );
                        }
                        if let Some(target) = inner.l1_for_generation(generation) {
                            target
                                .insert(loader_key, L1Entry::new(payload.as_ref().clone(), ttl))
                                .await;
                        }
                    }
                }
                Ok::<Arc<String>, ClientError>(payload)
            })
            .await
            .map_err(|SingleFlightError::Loader(error)| error)?;

        serde_json::from_str::<T>(&payload).map_err(|error| {
            ClientError::Serialization(format!("deserialize cached payload: {error}"))
        })
    }
}

/// 判断缓存值是否代表“空结果”（空结果只写负缓存，不写正缓存）。
trait CacheValue {
    fn is_empty_result(&self) -> bool;
}

impl CacheValue for SearchPage {
    fn is_empty_result(&self) -> bool {
        self.results.is_empty()
    }
}

impl CacheValue for MediaInfo {
    fn is_empty_result(&self) -> bool {
        self.title.trim().is_empty()
    }
}

impl CacheValue for SeasonInfo {
    fn is_empty_result(&self) -> bool {
        self.episodes.is_empty()
    }
}

/// 将 loader 错误归类为可写入的负缓存类别；`None` 表示不缓存。
///
/// `NotFound`（含 404）与暂时性错误（超时/网络/限流/熔断/5xx/429/非法响应）
/// 分别缓存 600s / 90s；配置、序列化、响应超限（既有约定：超限响应不缓存）
/// 与其它 4xx 不缓存。
fn negative_kind_for_error(error: &ClientError) -> Option<NegativeCacheKind> {
    if error.is_not_found() {
        return Some(NegativeCacheKind::NotFound);
    }
    match error {
        ClientError::Timeout(_)
        | ClientError::Http(_)
        | ClientError::RateLimited { .. }
        | ClientError::CircuitOpen(_)
        | ClientError::InvalidResponse(_) => Some(NegativeCacheKind::Transient),
        ClientError::Status { status, .. } if *status >= 500 || *status == 429 => {
            Some(NegativeCacheKind::Transient)
        }
        _ => None,
    }
}

/// 负缓存命中时返回的等价错误（不回显键、URL 或上游响应，避免泄漏凭据）。
fn negative_cache_error(kind: NegativeCacheKind) -> ClientError {
    match kind {
        NegativeCacheKind::NotFound => {
            ClientError::NotFound("cached negative result: provider reported not found".to_owned())
        }
        NegativeCacheKind::Transient => ClientError::Status {
            status: 503,
            message: "cached negative result: provider temporarily unavailable".to_owned(),
        },
    }
}

fn build_l1(config: &ScraperConfig) -> Cache<String, L1Entry> {
    Cache::builder()
        .max_capacity(config.l1_max_bytes.max(1))
        .weigher(|key: &String, value: &L1Entry| -> u32 {
            let weight = key
                .len()
                .saturating_add(value.payload.len())
                .saturating_add(L1_ENTRY_OVERHEAD_BYTES);
            u32::try_from(weight).unwrap_or(u32::MAX)
        })
        .time_to_live(config.cache_ttl)
        .build()
}

/// 比较“有效配置”：只比较实际参与运行时的字段（未配置凭据的 TMDB 与
/// `None` 等价，未启用的豆瓣与不存在等价）。
fn configs_effectively_equal(old: &ScraperConfig, new: &ScraperConfig) -> bool {
    if old.cache_ttl != new.cache_ttl
        || old.l1_max_bytes != new.l1_max_bytes
        || old.l1_max_entry_bytes != new.l1_max_entry_bytes
        || old.l2_max_entries != new.l2_max_entries
    {
        return false;
    }
    let old_tmdb = old.tmdb.as_ref().filter(|config| config.has_credentials());
    let new_tmdb = new.tmdb.as_ref().filter(|config| config.has_credentials());
    let tmdb_equal = match (old_tmdb, new_tmdb) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.base_url == right.base_url
                && left.api_key == right.api_key
                && left.bearer_token == right.bearer_token
                && left.language == right.language
                && left.timeout == right.timeout
        }
        _ => false,
    };
    if !tmdb_equal {
        return false;
    }
    let old_douban = old.douban.enabled.then_some(&old.douban);
    let new_douban = new.douban.enabled.then_some(&new.douban);
    match (old_douban, new_douban) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.base_url == right.base_url && left.timeout == right.timeout
        }
        _ => false,
    }
}

/// 仅当数据源配置（TMDB key/token/base_url/language、豆瓣 base_url/enabled）
/// 或 L1 字节/TTL 上限变化时需要重建 L1；L2 条目上限变化不重建。
fn l1_should_rebuild(old: &ScraperConfig, new: &ScraperConfig) -> bool {
    if old.cache_ttl != new.cache_ttl
        || old.l1_max_bytes != new.l1_max_bytes
        || old.l1_max_entry_bytes != new.l1_max_entry_bytes
    {
        return true;
    }
    let tmdb_changed = match (&old.tmdb, &new.tmdb) {
        (None, None) => false,
        (Some(left), Some(right)) => {
            left.api_key != right.api_key
                || left.bearer_token != right.bearer_token
                || left.base_url != right.base_url
                || left.language != right.language
        }
        _ => true,
    };
    if tmdb_changed {
        return true;
    }
    old.douban.base_url != new.douban.base_url || old.douban.enabled != new.douban.enabled
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    Any,
    Movie,
    Tv,
}

impl SearchKind {
    fn from_hint(type_name: Option<&str>) -> Self {
        match type_name.and_then(MediaType::parse_input) {
            Some(MediaType::Movie) => Self::Movie,
            Some(MediaType::Tv) => Self::Tv,
            _ => Self::Any,
        }
    }

    /// 缓存键中的媒体类型标记（避免 movie / tv 搜索结果串缓存）。
    fn cache_token(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }

    /// 请求的媒体类型过滤条件；`Any` 不过滤。
    fn media_type(self) -> Option<MediaType> {
        match self {
            Self::Any => None,
            Self::Movie => Some(MediaType::Movie),
            Self::Tv => Some(MediaType::Tv),
        }
    }
}

fn unix_now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn fingerprint(text: &str) -> u64 {
    // FNV-1a 64-bit：用于把 base_url 折叠进缓存键，避免热更新 base_url 后
    // 继续命中旧数据源的结果。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn filter_search_kind(results: &mut Vec<MediaInfo>, kind: SearchKind) {
    match kind {
        SearchKind::Movie => results.retain(|info| info.media_type == MediaType::Movie),
        SearchKind::Tv => results.retain(|info| info.media_type == MediaType::Tv),
        SearchKind::Any => {}
    }
}

fn meta_type_hint(meta: &omni_meta::MetaInfo) -> Option<&'static str> {
    match meta.media_type {
        MediaType::Movie => Some("movie"),
        MediaType::Tv => Some("tv"),
        _ => None,
    }
}

fn recognition_query(meta: &omni_meta::MetaInfo) -> String {
    let candidates = [
        meta.name.as_str(),
        meta.cn_name.as_str(),
        meta.en_name.as_str(),
        meta.title.as_str(),
    ];
    candidates
        .into_iter()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn select_best_match(
    mut results: Vec<MediaInfo>,
    meta: &omni_meta::MetaInfo,
    kind: SearchKind,
) -> Option<MediaInfo> {
    if let Some(expected) = kind.media_type() {
        results.retain(|info| info.media_type == expected);
    }
    let year = meta.year.trim();
    let names: Vec<&str> = [
        meta.name.as_str(),
        meta.cn_name.as_str(),
        meta.en_name.as_str(),
    ]
    .into_iter()
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .collect();

    let matches_year = |info: &MediaInfo| year.is_empty() || info.year.as_deref() == Some(year);
    if let Some(found) = results
        .iter()
        .find(|info| matches_year(info) && title_matches(info, &names))
    {
        return Some(found.clone());
    }
    if let Some(found) = results.iter().find(|info| matches_year(info)) {
        return Some(found.clone());
    }
    results.into_iter().next()
}

fn title_matches(info: &MediaInfo, names: &[&str]) -> bool {
    let candidates = [Some(info.title.as_str()), info.original_title.as_deref()];
    candidates
        .into_iter()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .any(|value| names.iter().any(|name| value.eq_ignore_ascii_case(name)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use omni_storage::{Database, MetadataCacheRepo};

    use super::{
        DEFAULT_L1_MAX_BYTES, DEFAULT_L1_MAX_ENTRY_BYTES, L1Entry, MediaScraper, MediaSources,
        ScraperConfig, build_l1, configs_effectively_equal, l1_should_rebuild,
    };
    use crate::douban::DoubanConfig;
    use crate::tmdb::TmdbConfig;

    async fn test_scraper(config: ScraperConfig) -> (MediaScraper, std::path::PathBuf) {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omnipilot-clients-unit-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("unit test temp dir is created");
        let database = Database::init(&format!("sqlite://{}", dir.join("test.db").display()), 1)
            .await
            .expect("unit test database initializes");
        let repo = MetadataCacheRepo::new(database.pool().clone());
        let scraper = MediaScraper::new(config, repo).expect("scraper builds");
        (scraper, dir)
    }

    #[test]
    fn media_sources_constructors_and_defaults() {
        assert_eq!(
            MediaSources::all(),
            MediaSources {
                tmdb: true,
                douban: true
            }
        );
        assert_eq!(
            MediaSources::tmdb_only(),
            MediaSources {
                tmdb: true,
                douban: false
            }
        );
        assert_eq!(
            MediaSources::douban_only(),
            MediaSources {
                tmdb: false,
                douban: true
            }
        );
        assert!(!MediaSources::all().is_empty());
        assert!(
            MediaSources {
                tmdb: false,
                douban: false
            }
            .is_empty()
        );
        assert_eq!(MediaSources::default(), MediaSources::all());
        assert_eq!(MediaSources::all().cache_token(), "all");
        assert_eq!(MediaSources::tmdb_only().cache_token(), "tmdb");
        assert_eq!(MediaSources::douban_only().cache_token(), "douban");
    }

    #[test]
    fn defaults_are_all_disabled_and_byte_bounded() {
        let config = ScraperConfig::default();
        assert!(config.tmdb.is_none());
        assert!(!config.douban.enabled);
        assert_eq!(config.l1_max_bytes, DEFAULT_L1_MAX_BYTES);
        assert_eq!(config.l1_max_entry_bytes, DEFAULT_L1_MAX_ENTRY_BYTES);
        assert_eq!(DEFAULT_L1_MAX_BYTES, 1024 * 1024);
        assert_eq!(DEFAULT_L1_MAX_ENTRY_BYTES, 512 * 1024);
    }

    #[test]
    fn config_debug_redacts_credentials() {
        let config = ScraperConfig {
            tmdb: Some(TmdbConfig {
                api_key: Some("SECRET_TMDB_KEY".to_owned()),
                bearer_token: Some("SECRET_BEARER_TOKEN".to_owned()),
                ..TmdbConfig::default()
            }),
            ..ScraperConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("SECRET_TMDB_KEY"));
        assert!(!rendered.contains("SECRET_BEARER_TOKEN"));
        assert!(rendered.contains("[REDACTED]"));
        let tmdb = format!("{:?}", config.tmdb);
        assert!(!tmdb.contains("SECRET_TMDB_KEY"));
        assert!(!tmdb.contains("SECRET_BEARER_TOKEN"));
    }

    #[test]
    fn l1_weigher_evicts_over_byte_capacity() {
        let config = ScraperConfig {
            l1_max_bytes: 1024,
            l1_max_entry_bytes: 512,
            ..ScraperConfig::default()
        };
        let cache = build_l1(&config);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("test runtime builds");
        runtime.block_on(async {
            for index in 0..10 {
                cache
                    .insert(
                        format!("key-{index}"),
                        L1Entry {
                            payload: "x".repeat(300),
                            expires_at: Instant::now() + Duration::from_secs(60),
                        },
                    )
                    .await;
            }
            cache.run_pending_tasks().await;
            assert!(
                cache.weighted_size() <= 1024,
                "weighted_size {} must stay within byte capacity",
                cache.weighted_size()
            );
            assert!(cache.entry_count() < 10, "byte capacity must evict entries");
            assert!(cache.weighted_size() > 0);
        });
    }

    #[test]
    fn l1_rebuild_only_on_relevant_config_changes() {
        let base = ScraperConfig::default();
        assert!(!l1_should_rebuild(&base, &base.clone()));

        let mut changed = base.clone();
        changed.l2_max_entries += 1;
        assert!(!l1_should_rebuild(&base, &changed));

        for mutate in [
            (|config: &mut ScraperConfig| config.cache_ttl = Duration::from_secs(1))
                as fn(&mut ScraperConfig),
            |config: &mut ScraperConfig| config.l1_max_bytes += 1,
            |config: &mut ScraperConfig| config.l1_max_entry_bytes += 1,
            |config: &mut ScraperConfig| config.douban.enabled = true,
            |config: &mut ScraperConfig| {
                config.douban.base_url = "https://other.example/v2".to_owned()
            },
            |config: &mut ScraperConfig| config.tmdb = Some(TmdbConfig::default()),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert!(l1_should_rebuild(&base, &changed));
        }

        let tmdb_base = ScraperConfig {
            tmdb: Some(TmdbConfig {
                api_key: Some("key-a".to_owned()),
                ..TmdbConfig::default()
            }),
            ..ScraperConfig::default()
        };
        let mut tmdb_changed = tmdb_base.clone();
        if let Some(tmdb) = tmdb_changed.tmdb.as_mut() {
            tmdb.api_key = Some("key-b".to_owned());
        }
        assert!(l1_should_rebuild(&tmdb_base, &tmdb_changed));
        let mut tmdb_changed = tmdb_base.clone();
        if let Some(tmdb) = tmdb_changed.tmdb.as_mut() {
            tmdb.bearer_token = Some("token".to_owned());
        }
        assert!(l1_should_rebuild(&tmdb_base, &tmdb_changed));
        let mut tmdb_changed = tmdb_base.clone();
        if let Some(tmdb) = tmdb_changed.tmdb.as_mut() {
            tmdb.language = "en-US".to_owned();
        }
        assert!(l1_should_rebuild(&tmdb_base, &tmdb_changed));
        let mut tmdb_changed = tmdb_base.clone();
        if let Some(tmdb) = tmdb_changed.tmdb.as_mut() {
            tmdb.base_url = "https://mirror.example/3".to_owned();
        }
        assert!(l1_should_rebuild(&tmdb_base, &tmdb_changed));
        let mut tmdb_unchanged = tmdb_base.clone();
        if let Some(tmdb) = tmdb_unchanged.tmdb.as_mut() {
            tmdb.timeout = Duration::from_secs(1);
        }
        assert!(!l1_should_rebuild(&tmdb_base, &tmdb_unchanged));
    }

    #[tokio::test]
    async fn update_config_swaps_l1_and_generation_atomically() {
        let (scraper, dir) = test_scraper(ScraperConfig::default()).await;
        let (l1_before, generation_before) = {
            let runtime = scraper.runtime_read();
            (Arc::clone(&runtime.l1), runtime.generation)
        };
        assert!(!scraper.has_tmdb());
        assert!(!scraper.has_douban());

        // L2 条目上限变化不重建 L1，但 generation 自增使旧 flight 不能再写 L1。
        scraper.update_config(ScraperConfig {
            l2_max_entries: 32,
            ..ScraperConfig::default()
        });
        let (l1_after, generation_after) = {
            let runtime = scraper.runtime_read();
            (Arc::clone(&runtime.l1), runtime.generation)
        };
        assert!(Arc::ptr_eq(&l1_before, &l1_after));
        assert_ne!(generation_before, generation_after);
        assert!(
            scraper.inner.l1_for_generation(generation_before).is_none(),
            "stale generation must not write the current L1"
        );
        assert!(scraper.inner.l1_for_generation(generation_after).is_some());

        // TTL 变化会重建 L1；旧 generation 不再可用。
        scraper.update_config(ScraperConfig {
            cache_ttl: Duration::from_secs(5),
            ..ScraperConfig::default()
        });
        let (l1_new, generation_new) = {
            let runtime = scraper.runtime_read();
            (Arc::clone(&runtime.l1), runtime.generation)
        };
        assert!(!Arc::ptr_eq(&l1_after, &l1_new));
        assert!(scraper.inner.l1_for_generation(generation_after).is_none());
        assert!(scraper.inner.l1_for_generation(generation_new).is_some());

        // TMDB 凭据出现会重建 L1 并让 has_tmdb 为 true。
        scraper.update_config(ScraperConfig {
            tmdb: Some(TmdbConfig {
                api_key: Some("unit-test-key".to_owned()),
                ..TmdbConfig::default()
            }),
            ..ScraperConfig::default()
        });
        assert!(scraper.has_tmdb());
        assert!(!scraper.has_douban());

        // 豆瓣启用会重建 L1 并让 has_douban 为 true。
        scraper.update_config(ScraperConfig {
            tmdb: Some(TmdbConfig {
                api_key: Some("unit-test-key".to_owned()),
                ..TmdbConfig::default()
            }),
            douban: DoubanConfig {
                enabled: true,
                ..DoubanConfig::default()
            },
            ..ScraperConfig::default()
        });
        assert!(scraper.has_douban());

        // 非法 base_url 的更新被拒绝，旧状态保留。
        scraper.update_config(ScraperConfig {
            tmdb: Some(TmdbConfig {
                base_url: "https://user:pw@example.com/3".to_owned(),
                api_key: Some("bad".to_owned()),
                ..TmdbConfig::default()
            }),
            ..ScraperConfig::default()
        });
        assert!(scraper.has_tmdb());
        assert!(scraper.has_douban());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn with_http_client_reuses_injected_transport_and_two_phase_update_is_atomic() {
        let (scraper, dir) = test_scraper(ScraperConfig::default()).await;
        let shared = scraper.http_client();
        assert!(scraper.http_client().ptr_eq(&shared));

        // 非法配置在 prepare 阶段就返回错误，且绝不改变当前运行态。
        let (l1_before, generation_before) = {
            let runtime = scraper.runtime_read();
            (Arc::clone(&runtime.l1), runtime.generation)
        };
        let error = scraper
            .prepare_update(ScraperConfig {
                tmdb: Some(TmdbConfig {
                    base_url: "https://user:pw@example.com/3".to_owned(),
                    api_key: Some("bad".to_owned()),
                    ..TmdbConfig::default()
                }),
                ..ScraperConfig::default()
            })
            .expect_err("invalid base_url must fail during prepare");
        assert!(error.to_string().contains("userinfo"));
        let (l1_unchanged, generation_unchanged) = {
            let runtime = scraper.runtime_read();
            (Arc::clone(&runtime.l1), runtime.generation)
        };
        assert!(Arc::ptr_eq(&l1_before, &l1_unchanged));
        assert_eq!(generation_before, generation_unchanged);
        assert!(!scraper.has_tmdb());

        // 有效配置无实质变化：install 直接 no-op，不递增 generation。
        let prepared = scraper
            .prepare_update(ScraperConfig {
                tmdb: Some(TmdbConfig::default()),
                ..ScraperConfig::default()
            })
            .expect("config without credentials is effectively unchanged");
        scraper.install_prepared(prepared);
        {
            let runtime = scraper.runtime_read();
            assert!(Arc::ptr_eq(&l1_before, &runtime.l1));
            assert_eq!(runtime.generation, generation_before);
        }

        // 实质变化：generation 自增、L1 重建，但注入的 HttpClient 实例保持不变。
        let prepared = scraper
            .prepare_update(ScraperConfig {
                tmdb: Some(TmdbConfig {
                    api_key: Some("unit-test-key".to_owned()),
                    ..TmdbConfig::default()
                }),
                ..ScraperConfig::default()
            })
            .expect("valid candidate builds");
        scraper.install_prepared(prepared);
        {
            let runtime = scraper.runtime_read();
            assert!(!Arc::ptr_eq(&l1_before, &runtime.l1));
            assert_ne!(runtime.generation, generation_before);
        }
        assert!(scraper.has_tmdb());
        assert!(scraper.http_client().ptr_eq(&shared));

        // 再次安装完全相同的有效配置：no-op，不再递增 generation。
        let generation_after_change = scraper.runtime_read().generation;
        let prepared = scraper
            .prepare_update(ScraperConfig {
                tmdb: Some(TmdbConfig {
                    api_key: Some("unit-test-key".to_owned()),
                    ..TmdbConfig::default()
                }),
                ..ScraperConfig::default()
            })
            .expect("same candidate builds");
        scraper.install_prepared(prepared);
        assert_eq!(scraper.runtime_read().generation, generation_after_change);

        // 缓存参数变化不重建 L1，但仍递增 generation 并保留共享传输层。
        let l1_after_change = {
            let runtime = scraper.runtime_read();
            Arc::clone(&runtime.l1)
        };
        let prepared = scraper
            .prepare_update(ScraperConfig {
                tmdb: Some(TmdbConfig {
                    api_key: Some("unit-test-key".to_owned()),
                    ..TmdbConfig::default()
                }),
                l2_max_entries: 64,
                ..ScraperConfig::default()
            })
            .expect("cache-only change builds");
        scraper.install_prepared(prepared);
        {
            let runtime = scraper.runtime_read();
            assert!(Arc::ptr_eq(&l1_after_change, &runtime.l1));
            assert_ne!(runtime.generation, generation_after_change);
        }
        assert!(scraper.http_client().ptr_eq(&shared));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn effective_config_equality_ignores_non_runtime_differences() {
        let base = ScraperConfig::default();
        let mutates = [
            (|config: &mut ScraperConfig| config.tmdb = Some(TmdbConfig::default()))
                as fn(&mut ScraperConfig),
            |config: &mut ScraperConfig| {
                config.douban.base_url = "https://other.example/v2".to_owned()
            },
        ];
        for mutate in mutates {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert!(configs_effectively_equal(&base, &changed));
        }
        let tmdb = ScraperConfig {
            tmdb: Some(TmdbConfig {
                api_key: Some("key-a".to_owned()),
                ..TmdbConfig::default()
            }),
            douban: DoubanConfig {
                enabled: true,
                ..DoubanConfig::default()
            },
            ..ScraperConfig::default()
        };
        assert!(configs_effectively_equal(&tmdb, &tmdb.clone()));
        let mut changed = tmdb.clone();
        if let Some(config) = changed.tmdb.as_mut() {
            config.timeout = Duration::from_secs(1);
        }
        assert!(!configs_effectively_equal(&tmdb, &changed));
        let mut changed = tmdb.clone();
        changed.douban.timeout = Duration::from_secs(1);
        assert!(!configs_effectively_equal(&tmdb, &changed));
        let mut changed = tmdb.clone();
        changed.douban.enabled = false;
        assert!(!configs_effectively_equal(&tmdb, &changed));
        let mut changed = tmdb.clone();
        changed.l2_max_entries += 1;
        assert!(!configs_effectively_equal(&tmdb, &changed));
    }

    #[test]
    fn negative_cache_classification_matches_contract() {
        use super::{negative_cache_error, negative_kind_for_error};
        use crate::error::ClientError;
        use crate::negative_cache::NegativeCacheKind;

        assert_eq!(
            negative_kind_for_error(&ClientError::NotFound("missing".to_owned())),
            Some(NegativeCacheKind::NotFound)
        );
        assert_eq!(
            negative_kind_for_error(&ClientError::Status {
                status: 404,
                message: "missing".to_owned(),
            }),
            Some(NegativeCacheKind::NotFound)
        );

        for error in [
            ClientError::Timeout("timed out".to_owned()),
            ClientError::Http("network".to_owned()),
            ClientError::RateLimited { retry_after_ms: 10 },
            ClientError::CircuitOpen("tmdb".to_owned()),
            ClientError::InvalidResponse("bad payload".to_owned()),
            ClientError::Status {
                status: 500,
                message: "boom".to_owned(),
            },
            ClientError::Status {
                status: 503,
                message: "boom".to_owned(),
            },
            ClientError::Status {
                status: 429,
                message: "slow down".to_owned(),
            },
        ] {
            assert_eq!(
                negative_kind_for_error(&error),
                Some(NegativeCacheKind::Transient),
                "unexpected classification for {error:?}"
            );
        }

        for error in [
            ClientError::Config("bad config".to_owned()),
            ClientError::Serialization("bad payload".to_owned()),
            ClientError::ResponseTooLarge { limit: 10 },
            ClientError::Status {
                status: 400,
                message: "bad request".to_owned(),
            },
            ClientError::Status {
                status: 401,
                message: "unauthorized".to_owned(),
            },
            ClientError::Status {
                status: 403,
                message: "forbidden".to_owned(),
            },
            ClientError::Busy("busy".to_owned()),
            ClientError::NoProvider,
        ] {
            assert_eq!(
                negative_kind_for_error(&error),
                None,
                "must not cache {error:?}"
            );
        }

        assert!(matches!(
            negative_cache_error(NegativeCacheKind::NotFound),
            ClientError::NotFound(_)
        ));
        assert!(matches!(
            negative_cache_error(NegativeCacheKind::Transient),
            ClientError::Status { status: 503, .. }
        ));
    }
}
