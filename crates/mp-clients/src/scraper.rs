use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use moka::future::Cache;
use mp_storage::MetadataCacheRepo;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::douban::{DoubanClient, DoubanConfig, is_tv_type_hint};
use crate::error::ClientError;
use crate::http::HttpClient;
use crate::model::{
    EpisodeInfo, MediaInfo, RecognizeContext, SearchPage, SeasonDetail, SeasonInfo,
};
use crate::singleflight::{SingleFlight, SingleFlightError};
use crate::tmdb::{TmdbClient, TmdbConfig};

const CACHE_KEY_VERSION: &str = "v1";
const SOURCE_TMDB: &str = "tmdb";
const SOURCE_DOUBAN: &str = "douban";
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_L1_CAPACITY: u64 = 256;
const DEFAULT_L2_MAX_ENTRIES: usize = 512;
const DEFAULT_GLOBAL_CONCURRENCY: usize = 16;
const DEFAULT_PER_SOURCE_CONCURRENCY: usize = 8;
const RECOGNIZE_SEARCH_COUNT: u32 = 8;

/// 媒体刮削器配置。
#[derive(Debug, Clone)]
pub struct ScraperConfig {
    /// TMDB 配置；`None` 表示未配置（不访问 TMDB）。
    pub tmdb: Option<TmdbConfig>,
    /// 豆瓣配置（`enabled == false` 时视为未配置）。
    pub douban: DoubanConfig,
    /// 缓存 TTL（L1 与 L2 共用，默认 24 小时）。
    pub cache_ttl: Duration,
    /// L1 内存缓存条目上限（默认 256，按条目有界且受 TTL 约束）。
    pub l1_capacity: u64,
    /// L2 SQLite 缓存条目软上限（默认 512）。
    pub l2_max_entries: usize,
    /// 全局网络并发上限（默认 16）。
    pub global_concurrency: usize,
    /// 单数据源网络并发上限（默认 8）。
    pub per_source_concurrency: usize,
}

impl Default for ScraperConfig {
    fn default() -> Self {
        Self {
            tmdb: None,
            douban: DoubanConfig::default(),
            cache_ttl: DEFAULT_CACHE_TTL,
            l1_capacity: DEFAULT_L1_CAPACITY,
            l2_max_entries: DEFAULT_L2_MAX_ENTRIES,
            global_concurrency: DEFAULT_GLOBAL_CONCURRENCY,
            per_source_concurrency: DEFAULT_PER_SOURCE_CONCURRENCY,
        }
    }
}

struct ScraperState {
    config: ScraperConfig,
    tmdb: Option<TmdbClient>,
    douban: Option<DoubanClient>,
}

impl ScraperState {
    fn build(config: ScraperConfig) -> Result<Self, ClientError> {
        let http = HttpClient::new(config.global_concurrency, config.per_source_concurrency)?;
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
            tmdb,
            douban,
        })
    }
}

struct ScraperInner {
    state: RwLock<ScraperState>,
    l1: RwLock<Cache<String, String>>,
    repo: MetadataCacheRepo,
    flights: SingleFlight<String, String>,
}

/// 多源元数据刮削器。
///
/// 读取路径：L1（moka，有界 + TTL）→ L2（SQLite，`MetadataCacheRepo`）→
/// `SingleFlight` 合并 → 数据源（熔断器 + 信号量限制的 HTTP）→ 回写 L1/L2。
/// L2 读失败只记日志并继续网络路径。`MediaScraper` 可克隆并在线
/// [`MediaScraper::update_config`] 热更新数据源配置。
#[derive(Clone)]
pub struct MediaScraper {
    inner: Arc<ScraperInner>,
}

impl MediaScraper {
    /// 创建刮削器。
    pub fn new(config: ScraperConfig, repo: MetadataCacheRepo) -> Result<Self, ClientError> {
        let l1 = build_l1(&config);
        let state = ScraperState::build(config)?;
        Ok(Self {
            inner: Arc::new(ScraperInner {
                state: RwLock::new(state),
                l1: RwLock::new(l1),
                repo,
                flights: SingleFlight::new(),
            }),
        })
    }

    /// 热更新配置（API key / base_url / 数据源开关 / 并发与缓存参数）。
    ///
    /// 新配置无法构建时（例如 base_url 非法）记录日志并保留旧配置。
    /// 仅当 `l1_capacity` 或 `cache_ttl` 变化时重建 L1 缓存。
    pub fn update_config(&self, config: ScraperConfig) {
        let rebuild_l1 = {
            let state = self.state_read();
            state.config.l1_capacity != config.l1_capacity
                || state.config.cache_ttl != config.cache_ttl
        };
        let new_l1 = rebuild_l1.then(|| build_l1(&config));
        match ScraperState::build(config) {
            Ok(state) => {
                *self.state_write() = state;
                if let Some(l1) = new_l1 {
                    *self
                        .inner
                        .l1
                        .write()
                        .unwrap_or_else(PoisonError::into_inner) = l1;
                }
            }
            Err(error) => {
                eprintln!("mp-clients: scraper config update rejected: {error}");
            }
        }
    }

    /// 是否配置了可用的 TMDB 数据源。
    #[must_use]
    pub fn has_tmdb(&self) -> bool {
        self.state_read().tmdb.is_some()
    }

    /// 是否配置了可用的豆瓣数据源。
    #[must_use]
    pub fn has_douban(&self) -> bool {
        self.state_read().douban.is_some()
    }

    /// 搜索媒体。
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
        let tmdb = self.tmdb_client();
        let douban = self.douban_client();
        if tmdb.is_none() && douban.is_none() {
            return Err(ClientError::NoProvider);
        }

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
                "{CACHE_KEY_VERSION}:{SOURCE_TMDB}:{op}:lang={}:q={title}:page={page}:base={:016x}",
                client.language().trim(),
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
                "{CACHE_KEY_VERSION}:{SOURCE_DOUBAN}:search_movie:q={title}:page={page}:count={count}:base={:016x}",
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
        match source.trim().to_ascii_lowercase().as_str() {
            "tmdb" | "themoviedb" => self.tmdb_detail(id, type_name).await,
            "douban" => self.douban_detail(id, type_name).await,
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
        let info = self.cached_tmdb_detail(&client, tmdb_id, true).await?;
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
            "{CACHE_KEY_VERSION}:{SOURCE_TMDB}:tv_season_detail:lang={}:id={tmdb_id}:season={season}:base={:016x}",
            client.language().trim(),
            fingerprint(client.base_url())
        );
        let loader_client = client.clone();
        let detail = self
            .cached::<SeasonDetail, _, _>(&key, SOURCE_TMDB, move || async move {
                loader_client.tv_season_detail(tmdb_id, season).await
            })
            .await?;
        Ok(detail.episodes)
    }

    /// 豆瓣详情（带电影/剧集回退，走缓存）。
    pub async fn douban_detail(
        &self,
        id: &str,
        type_name: Option<&str>,
    ) -> Result<MediaInfo, ClientError> {
        let Some(client) = self.douban_client() else {
            return Err(ClientError::NoProvider);
        };
        let id = id.trim();
        if id.is_empty() {
            return Err(ClientError::Config(
                "douban id must not be empty".to_owned(),
            ));
        }
        let hint = if is_tv_type_hint(type_name) {
            "tv"
        } else if SearchKind::from_hint(type_name) == SearchKind::Movie {
            "movie"
        } else {
            "auto"
        };
        let key = format!(
            "{CACHE_KEY_VERSION}:{SOURCE_DOUBAN}:detail:id={id}:type={hint}:base={:016x}",
            fingerprint(client.base_url())
        );
        let id_owned = id.to_owned();
        let type_owned = type_name.map(str::to_owned);
        self.cached::<MediaInfo, _, _>(&key, SOURCE_DOUBAN, move || async move {
            client.detail(&id_owned, type_owned.as_deref()).await
        })
        .await
    }

    /// 用本地识别结果刮削媒体信息（最佳努力）。
    ///
    /// 优先使用 `meta.media_source` / `meta.media_id` 取详情；否则按
    /// `meta.name`（或 `meta.title`）+ 类型 + 年份搜索并挑选最匹配的结果。
    /// 没有可用数据源或数据源全部失败时返回 `Ok(None)`，不使本地识别失败。
    pub async fn recognize_media(
        &self,
        meta: &mp_meta::MetaInfo,
    ) -> Result<Option<MediaInfo>, ClientError> {
        if !self.has_tmdb() && !self.has_douban() {
            return Ok(None);
        }
        let type_hint = meta_type_hint(meta);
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
            if let Ok(info) = self.detail(source, id, type_hint).await {
                if !info.title.trim().is_empty() {
                    return Ok(Some(info));
                }
            }
        }

        let query = recognition_query(meta);
        if query.is_empty() {
            return Ok(None);
        }
        let page = match self
            .search(&query, type_hint, 1, RECOGNIZE_SEARCH_COUNT)
            .await
        {
            Ok(page) => page,
            Err(_) => return Ok(None),
        };
        Ok(select_best_match(page.results, meta))
    }

    /// 识别标题并做最佳努力刮削：`meta_info` 始终存在，无可用数据源时
    /// `media_info` 为 `None`。
    pub async fn recognize_title(
        &self,
        title: &str,
        subtitle: &str,
    ) -> Result<RecognizeContext, ClientError> {
        let rules = mp_meta::CustomWordRules::empty();
        let meta_info = mp_meta::recognize_title(title, subtitle, &rules);
        let media_info = self.recognize_media(&meta_info).await.unwrap_or(None);
        Ok(RecognizeContext {
            meta_info,
            media_info,
        })
    }

    /// 识别文件路径并做最佳努力刮削。
    pub async fn recognize_path(&self, path: &str) -> Result<RecognizeContext, ClientError> {
        let rules = mp_meta::CustomWordRules::empty();
        let meta_info = mp_meta::recognize_path(path, &rules);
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
    ) -> Result<MediaInfo, ClientError> {
        let Some(client) = self.tmdb_client() else {
            return Err(ClientError::NoProvider);
        };
        let tmdb_id: u64 = id
            .trim()
            .parse()
            .map_err(|_| ClientError::Config(format!("invalid tmdb id: {id}")))?;
        match SearchKind::from_hint(type_name) {
            SearchKind::Movie => self.cached_tmdb_detail(&client, tmdb_id, false).await,
            SearchKind::Tv => self.cached_tmdb_detail(&client, tmdb_id, true).await,
            SearchKind::Any => match self.cached_tmdb_detail(&client, tmdb_id, false).await {
                Ok(info) if !info.title.trim().is_empty() => Ok(info),
                Ok(empty) => match self.cached_tmdb_detail(&client, tmdb_id, true).await {
                    Ok(info) if !info.title.trim().is_empty() => Ok(info),
                    Ok(_) => Ok(empty),
                    Err(error) if error.is_not_found() => Ok(empty),
                    Err(error) => Err(error),
                },
                Err(error) if error.is_not_found() => {
                    match self.cached_tmdb_detail(&client, tmdb_id, true).await {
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
    ) -> Result<MediaInfo, ClientError> {
        let op = if tv { "tv_detail" } else { "movie_detail" };
        let key = format!(
            "{CACHE_KEY_VERSION}:{SOURCE_TMDB}:{op}:lang={}:id={tmdb_id}:base={:016x}",
            client.language().trim(),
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
        self.state_read().tmdb.clone()
    }

    fn douban_client(&self) -> Option<DoubanClient> {
        self.state_read().douban.clone()
    }

    fn state_read(&self) -> RwLockReadGuard<'_, ScraperState> {
        self.inner
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn state_write(&self) -> RwLockWriteGuard<'_, ScraperState> {
        self.inner
            .state
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn l1(&self) -> Cache<String, String> {
        self.inner
            .l1
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn cached<T, F, Fut>(
        &self,
        cache_key: &str,
        provider: &str,
        loader: F,
    ) -> Result<T, ClientError>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<T, ClientError>> + Send,
    {
        let l1 = self.l1();
        let l1_key = cache_key.to_owned();
        if let Some(payload) = l1.get(&l1_key).await {
            match serde_json::from_str::<T>(&payload) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    eprintln!(
                        "mp-clients: dropping undecodable L1 cache entry {cache_key}: {error}"
                    );
                    l1.invalidate(&l1_key).await;
                }
            }
        }

        match self.inner.repo.get(cache_key).await {
            Ok(Some(payload)) => match serde_json::from_str::<T>(&payload) {
                Ok(value) => {
                    l1.insert(l1_key.clone(), payload).await;
                    return Ok(value);
                }
                Err(error) => {
                    eprintln!(
                        "mp-clients: ignoring undecodable L2 cache entry {cache_key}: {error}"
                    );
                }
            },
            Ok(None) => {}
            Err(error) => {
                eprintln!("mp-clients: L2 cache read failed for {cache_key}: {error}");
            }
        }

        let (ttl, max_entries) = {
            let state = self.state_read();
            (state.config.cache_ttl, state.config.l2_max_entries)
        };
        let repo = self.inner.repo.clone();
        let flight_key = cache_key.to_owned();
        let provider_name = provider.to_owned();
        let payload = self
            .inner
            .flights
            .run(flight_key, move || async move {
                let value = loader().await?;
                let payload = serde_json::to_string(&value).map_err(|error| {
                    ClientError::Serialization(format!(
                        "serialize {provider_name} cache payload: {error}"
                    ))
                })?;
                if let Err(error) = repo
                    .put_with_limit(cache_key, &provider_name, &payload, ttl, max_entries)
                    .await
                {
                    eprintln!("mp-clients: L2 cache write failed for {cache_key}: {error}");
                }
                Ok::<String, ClientError>(payload)
            })
            .await
            .map_err(|SingleFlightError::Loader(error)| error)?;

        l1.insert(l1_key, payload.clone()).await;
        serde_json::from_str::<T>(&payload).map_err(|error| {
            ClientError::Serialization(format!("deserialize cached payload: {error}"))
        })
    }
}

fn build_l1(config: &ScraperConfig) -> Cache<String, String> {
    Cache::builder()
        .max_capacity(config.l1_capacity.max(1))
        .time_to_live(config.cache_ttl)
        .build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    Any,
    Movie,
    Tv,
}

impl SearchKind {
    fn from_hint(type_name: Option<&str>) -> Self {
        let Some(raw) = type_name else {
            return Self::Any;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "电影" | "movie" | "film" => Self::Movie,
            "电视剧" | "tv" | "series" | "剧集" => Self::Tv,
            _ => Self::Any,
        }
    }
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

fn meta_type_hint(meta: &mp_meta::MetaInfo) -> Option<&str> {
    let raw = meta.media_type.trim();
    if raw.is_empty() || raw == "未知" {
        None
    } else {
        Some(raw)
    }
}

fn recognition_query(meta: &mp_meta::MetaInfo) -> String {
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

fn select_best_match(results: Vec<MediaInfo>, meta: &mp_meta::MetaInfo) -> Option<MediaInfo> {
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
    let candidates = [
        Some(info.title.as_str()),
        info.en_title.as_deref(),
        info.original_title.as_deref(),
    ];
    candidates
        .into_iter()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .any(|value| names.iter().any(|name| value.eq_ignore_ascii_case(name)))
}
