//! Emby / Jellyfin / Plex 异步媒体服务器驱动。
//!
//! 安全边界：
//! - `base_url` 复用 [`validate_base_url`]（拒绝 userinfo/query/fragment/控制字符）；
//! - 认证头只通过请求头传递（`X-Emby-Token` / `X-Plex-Token`），绝不放进 URL query；
//! - 每个请求都受 `MediaServerControlRegistry` 有界缓存（moka 容量 64）、单服务器
//!   `Semaphore(4)`、`ProviderKind::MediaServer` 数据源并发与独立熔断器约束；
//! - 响应体受共享客户端 4 MiB 硬上限保护；错误文本在截断前完成 API Key 精确脱敏；
//! - `Debug` 绝不输出 API Key。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use moka::sync::Cache;
use omni_core::MediaType;
use omni_storage::{MAX_EPISODE_NUMBER, MediaServerKind, MediaServerRecord};
use serde_json::Value;
use tokio::sync::Semaphore;
use url::Url;
use zeroize::Zeroizing;

use crate::circuit::{CircuitBreaker, CircuitBreakerConfig};
use crate::error::ClientError;
use crate::http::{HttpClient, HttpMethod, MediaServerHttpRequest, validate_base_url};

/// 媒体服务器控制状态缓存容量上限（moka）。
pub const MEDIA_SERVER_CONTROL_MAX_CAPACITY: u64 = 64;
/// 单个媒体服务器并发上限。
pub const MEDIA_SERVER_PER_CONCURRENCY: usize = 4;
/// 控制状态空闲淘汰时间。
const MEDIA_SERVER_CONTROL_TIME_TO_IDLE: Duration = Duration::from_secs(30 * 60);
/// 判存查询最多返回的候选条目数。
const LIBRARY_QUERY_LIMIT: usize = 50;
/// Plex 搜索最多返回的候选条目数。
const PLEX_SEARCH_LIMIT: usize = 25;
/// 分集分页每页条数（保持在 4 MiB 响应上限内）。
const EPISODE_PAGE_SIZE: usize = 200;
/// 一次最多翻多少页；到了上限还没完就报错，不拿半截结果当全部。
const MAX_LIBRARY_PAGES: usize = 1_000;

/// 单个媒体服务器的有界控制状态：独立熔断器 + 单服务器并发信号量。
#[derive(Debug)]
pub struct MediaServerControlState {
    /// 服务器级熔断器。
    pub breaker: CircuitBreaker,
    /// 单服务器并发信号量（容量 4）。
    pub semaphore: Arc<Semaphore>,
}

impl MediaServerControlState {
    fn new() -> Self {
        Self {
            breaker: CircuitBreaker::new(CircuitBreakerConfig::default()),
            semaphore: Arc::new(Semaphore::new(MEDIA_SERVER_PER_CONCURRENCY)),
        }
    }
}

/// 有界媒体服务器控制状态注册表（moka，容量上限 64，空闲 30 分钟淘汰）。
#[derive(Clone)]
pub struct MediaServerControlRegistry {
    cache: Cache<i64, Arc<MediaServerControlState>>,
}

impl fmt::Debug for MediaServerControlRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaServerControlRegistry")
            .field("capacity", &MEDIA_SERVER_CONTROL_MAX_CAPACITY)
            .finish()
    }
}

impl MediaServerControlRegistry {
    /// 创建空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: Cache::builder()
                .max_capacity(MEDIA_SERVER_CONTROL_MAX_CAPACITY)
                .time_to_idle(MEDIA_SERVER_CONTROL_TIME_TO_IDLE)
                .build(),
        }
    }

    /// 取得（或创建）指定媒体服务器的控制状态。
    #[must_use]
    pub fn state(&self, server_id: i64) -> Arc<MediaServerControlState> {
        self.cache
            .get_with(server_id, || Arc::new(MediaServerControlState::new()))
    }

    /// 淘汰单个服务器的控制状态（熔断器与并发状态）。
    pub fn evict(&self, server_id: i64) {
        self.cache.invalidate(&server_id);
    }

    /// 清空全部控制状态。
    pub fn clear(&self) {
        self.cache.invalidate_all();
    }

    /// 当前缓存条目数（先结算 moka 待处理任务）。
    #[must_use]
    pub fn len(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }

    /// 缓存是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for MediaServerControlRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 连接测试返回的服务器身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaServerIdentity {
    /// 服务器名称。
    pub name: String,
    /// 服务器版本（若上游返回）。
    pub version: Option<String>,
}

/// 媒体库判存查询。
#[derive(Debug, Clone)]
pub struct MediaLibraryQuery {
    /// 标题（用于精确标题回退匹配）。
    pub title: String,
    /// 年份（可选；提供时要求候选年份精确一致）。
    pub year: Option<i64>,
    /// 媒体类型（仅 `movie` / `tv`）。
    pub media_type: MediaType,
    /// 数据源（`tmdb` / `douban`）。
    pub media_source: String,
    /// 数据源原生 ID。
    pub media_id: String,
}

impl MediaLibraryQuery {
    /// 构造媒体库判存查询。
    #[must_use]
    pub fn new(
        title: impl Into<String>,
        year: Option<i64>,
        media_type: MediaType,
        media_source: impl Into<String>,
        media_id: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            year,
            media_type,
            media_source: media_source.into(),
            media_id: media_id.into(),
        }
    }

    /// 当数据源为 TMDB 且 ID 为纯数字时返回该 ID（用于 provider id 精确判存）。
    fn tmdb_id(&self) -> Option<&str> {
        if self.media_source.trim().eq_ignore_ascii_case("tmdb")
            && !self.media_id.is_empty()
            && self.media_id.chars().all(|ch| ch.is_ascii_digit())
        {
            Some(self.media_id.as_str())
        } else {
            None
        }
    }
}

/// Emby / Jellyfin / Plex 统一媒体服务器客户端。
#[derive(Clone)]
pub struct MediaServerClient {
    http: HttpClient,
    server_id: i64,
    kind: MediaServerKind,
    base_url: Url,
    api_key: Option<Zeroizing<String>>,
    timeout: Duration,
}

impl fmt::Debug for MediaServerClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaServerClient")
            .field("server_id", &self.server_id)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url.as_str())
            .field(
                "api_key",
                &self.api_key.as_ref().map(|_| omni_core::REDACTED),
            )
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl MediaServerClient {
    /// 从存储记录构造客户端：校验 `base_url`，API Key 放入 `Zeroizing`。
    ///
    /// # Errors
    ///
    /// `base_url` 不合法或无法解析时返回 [`ClientError::Config`]。
    pub fn from_record(http: HttpClient, record: &MediaServerRecord) -> Result<Self, ClientError> {
        validate_base_url(&record.base_url)?;
        let base_url = Url::parse(record.base_url.trim())
            .map_err(|error| ClientError::Config(format!("invalid base_url: {error}")))?;
        let api_key = record
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| Zeroizing::new(value.to_owned()));
        let timeout_secs = record.timeout_secs.clamp(1, 120);
        let timeout = Duration::from_secs(u64::try_from(timeout_secs).unwrap_or(15));
        Ok(Self {
            http,
            server_id: record.id,
            kind: record.kind,
            base_url,
            api_key,
            timeout,
        })
    }

    /// 服务器类型。
    #[must_use]
    pub fn kind(&self) -> MediaServerKind {
        self.kind
    }

    /// 测试连接并返回服务器名与版本。
    ///
    /// Emby / Jellyfin：`GET /System/Info`；Plex：`GET /identity`（名称缺失时回退
    /// `GET /` 读取 `friendlyName`）。
    pub async fn test_connection(&self) -> Result<MediaServerIdentity, ClientError> {
        match self.kind {
            MediaServerKind::Emby | MediaServerKind::Jellyfin => self.test_emby_like().await,
            MediaServerKind::Plex => self.test_plex().await,
        }
    }

    /// 触发媒体库刷新。
    ///
    /// Emby / Jellyfin：`POST /Library/Refresh`；Plex：`GET /library/sections/all/refresh`。
    pub async fn refresh_library(&self) -> Result<(), ClientError> {
        match self.kind {
            MediaServerKind::Emby | MediaServerKind::Jellyfin => {
                let url = self.endpoint("/Library/Refresh")?;
                self.send(HttpMethod::Post, &url).await.map(|_| ())
            }
            MediaServerKind::Plex => {
                let url = self.endpoint("/library/sections/all/refresh")?;
                self.send(HttpMethod::Get, &url).await.map(|_| ())
            }
        }
    }

    /// 判断媒体库中是否已存在目标电影/剧集。
    ///
    /// Emby / Jellyfin 优先按 TMDB provider id 精确查询，未命中或非 TMDB 数据源
    /// 时回退到标题（+年份）精确匹配；Plex 先查 `/library/all`，不可用时回退
    /// `/hubs/search`。两者共用同一条规则：同一次结果里有带目标 TMDB 编号的
    /// 条目就只认这些；一个都没有才按标题（+年份）找，带其他 TMDB 编号的不认。
    pub async fn has_item(&self, query: &MediaLibraryQuery) -> Result<bool, ClientError> {
        if query.title.trim().is_empty() && query.tmdb_id().is_none() {
            return Ok(false);
        }
        match self.kind {
            MediaServerKind::Emby | MediaServerKind::Jellyfin => {
                Ok(!self.find_items_emby_like(query).await?.is_empty())
            }
            MediaServerKind::Plex => Ok(!self.find_items_plex(query).await?.is_empty()),
        }
    }

    /// 返回剧集某一季在库中真实存在（有文件）的集号，升序去重（上限
    /// [`MAX_EPISODE_NUMBER`]）；电影仍用 [`Self::has_item`]。
    pub async fn library_episodes(
        &self,
        query: &MediaLibraryQuery,
        season: i64,
    ) -> Result<Vec<u32>, ClientError> {
        if !matches!(query.media_type, MediaType::Tv)
            || (query.title.trim().is_empty() && query.tmdb_id().is_none())
        {
            return Ok(Vec::new());
        }
        let mut episodes = match self.kind {
            MediaServerKind::Emby | MediaServerKind::Jellyfin => {
                self.library_episodes_emby_like(query, season).await?
            }
            MediaServerKind::Plex => self.library_episodes_plex(query, season).await?,
        };
        episodes.sort_unstable();
        episodes.dedup();
        Ok(episodes)
    }

    fn endpoint(&self, path: &str) -> Result<Url, ClientError> {
        let base = self.base_url.as_str().trim_end_matches('/');
        Url::parse(&format!("{base}{path}"))
            .map_err(|error| ClientError::Config(format!("invalid media server endpoint: {error}")))
    }

    fn api_key(&self) -> Result<&str, ClientError> {
        self.api_key
            .as_ref()
            .map(|key| key.as_str())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| ClientError::Config("media server api key is not configured".to_owned()))
    }

    fn headers<'a>(&self, api_key: &'a str) -> Vec<(&'static str, &'a str)> {
        match self.kind {
            MediaServerKind::Emby | MediaServerKind::Jellyfin => {
                vec![("X-Emby-Token", api_key), ("Accept", "application/json")]
            }
            MediaServerKind::Plex => vec![
                ("X-Plex-Token", api_key),
                ("Accept", "application/json"),
                ("X-Plex-Product", "OmniPilot"),
                ("X-Plex-Version", env!("CARGO_PKG_VERSION")),
                ("X-Plex-Client-Identifier", "omnipilot"),
            ],
        }
    }

    async fn send(&self, method: HttpMethod, url: &Url) -> Result<Vec<u8>, ClientError> {
        let api_key = self.api_key()?;
        let headers = self.headers(api_key);
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, *value))
            .collect();
        self.http
            .media_server_request(MediaServerHttpRequest {
                server_id: self.server_id,
                method,
                url,
                headers: &header_refs,
                timeout: self.timeout,
                secrets: &[api_key],
            })
            .await
    }

    async fn get_json(&self, url: &Url) -> Result<Value, ClientError> {
        let bytes = self.send(HttpMethod::Get, url).await?;
        serde_json::from_slice(&bytes).map_err(|error| {
            ClientError::InvalidResponse(format!("{} returned invalid json: {error}", self.kind))
        })
    }

    async fn test_emby_like(&self) -> Result<MediaServerIdentity, ClientError> {
        let url = self.endpoint("/System/Info")?;
        let value = self.get_json(&url).await?;
        let name = value
            .get("ServerName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                ClientError::InvalidResponse(format!(
                    "{} System/Info response is missing ServerName",
                    self.kind
                ))
            })?
            .to_owned();
        let version = value
            .get("Version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_owned);
        Ok(MediaServerIdentity { name, version })
    }

    async fn test_plex(&self) -> Result<MediaServerIdentity, ClientError> {
        let identity_url = self.endpoint("/identity")?;
        let identity = self.get_json(&identity_url).await?;
        let container = plex_container(&identity)?;
        let version = container
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_owned);
        let friendly = container
            .get("friendlyName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        if let Some(name) = friendly {
            return Ok(MediaServerIdentity { name, version });
        }
        // `/identity` 通常不包含 friendlyName，回退 `GET /` 读取服务器名称。
        let root_url = self.endpoint("/")?;
        match self.get_json(&root_url).await {
            Ok(root) => {
                let root_container = plex_container(&root).ok();
                let name = root_container
                    .and_then(|container| container.get("friendlyName"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        container
                            .get("machineIdentifier")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "Plex".to_owned());
                let version = version.or_else(|| {
                    root_container
                        .and_then(|container| container.get("version"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                });
                Ok(MediaServerIdentity { name, version })
            }
            Err(_) => {
                let name = container
                    .get("machineIdentifier")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "Plex".to_owned());
                Ok(MediaServerIdentity { name, version })
            }
        }
    }

    fn emby_items<'a>(&self, value: &'a Value) -> Result<&'a [Value], ClientError> {
        value
            .get("Items")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                ClientError::InvalidResponse(format!(
                    "{} Items response is missing Items",
                    self.kind
                ))
            })
    }

    async fn find_items_emby_like(
        &self,
        query: &MediaLibraryQuery,
    ) -> Result<Vec<String>, ClientError> {
        if let Some(tmdb_id) = query.tmdb_id() {
            let mut url = self.endpoint("/Items")?;
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("Recursive", "true");
                pairs.append_pair("IncludeItemTypes", "Movie,Series");
                pairs.append_pair("Fields", "ProviderIds,ProductionYear");
                pairs.append_pair("AnyProviderIdEquals", &format!("tmdb.{tmdb_id}"));
                pairs.append_pair("Limit", &LIBRARY_QUERY_LIMIT.to_string());
            }
            let value = self.get_json(&url).await?;
            let ids = select_matches(
                query,
                emby_candidates(self.emby_items(&value)?, query.media_type),
                false,
            );
            if !ids.is_empty() {
                return Ok(ids);
            }
        }
        // 标题（+年份）回退。
        let mut url = self.endpoint("/Items")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("Recursive", "true");
            pairs.append_pair("IncludeItemTypes", "Movie,Series");
            pairs.append_pair("Fields", "ProviderIds,ProductionYear");
            pairs.append_pair("SearchTerm", query.title.trim());
            pairs.append_pair("Limit", &LIBRARY_QUERY_LIMIT.to_string());
        }
        let value = self.get_json(&url).await?;
        Ok(select_matches(
            query,
            emby_candidates(self.emby_items(&value)?, query.media_type),
            true,
        ))
    }

    async fn library_episodes_emby_like(
        &self,
        query: &MediaLibraryQuery,
        season: i64,
    ) -> Result<Vec<u32>, ClientError> {
        let mut episodes = Vec::new();
        for series_id in self.find_items_emby_like(query).await? {
            self.each_page(
                |start| {
                    let mut url = self.endpoint(&format!("/Shows/{series_id}/Episodes"))?;
                    url.query_pairs_mut()
                        .append_pair("Season", &season.to_string())
                        .append_pair("IsMissing", "false")
                        .append_pair("StartIndex", &start.to_string())
                        .append_pair("Limit", &EPISODE_PAGE_SIZE.to_string());
                    Ok(url)
                },
                |value| self.emby_items(value),
                |items| {
                    episodes.extend(episode_numbers(
                        items,
                        season,
                        "ParentIndexNumber",
                        "IndexNumber",
                        |item| {
                            item.get("LocationType")
                                .and_then(Value::as_str)
                                .is_some_and(|kind| kind.eq_ignore_ascii_case("virtual"))
                        },
                    ));
                },
            )
            .await?;
        }
        Ok(episodes)
    }

    async fn find_items_plex(&self, query: &MediaLibraryQuery) -> Result<Vec<String>, ClientError> {
        let mut url = self.endpoint("/library/all")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("title", query.title.trim());
            pairs.append_pair("limit", &LIBRARY_QUERY_LIMIT.to_string());
            pairs.append_pair("includeGuids", "1");
        }
        let value = match self.get_json(&url).await {
            Ok(value) => value,
            Err(error) if plex_fallback_allowed(&error) => {
                return self.search_plex_hubs_items(query).await;
            }
            Err(error) => return Err(error),
        };
        let found = plex_find_items(&value, query)?;
        if !found.is_empty() || query.title.trim().is_empty() {
            return Ok(found);
        }
        self.search_plex_hubs_items(query).await
    }

    async fn search_plex_hubs_items(
        &self,
        query: &MediaLibraryQuery,
    ) -> Result<Vec<String>, ClientError> {
        let mut url = self.endpoint("/hubs/search")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("query", query.title.trim());
            pairs.append_pair("limit", &PLEX_SEARCH_LIMIT.to_string());
            pairs.append_pair("includeGuids", "1");
        }
        let value = self.get_json(&url).await?;
        plex_find_items(&value, query)
    }

    async fn library_episodes_plex(
        &self,
        query: &MediaLibraryQuery,
        season: i64,
    ) -> Result<Vec<u32>, ClientError> {
        let mut episodes = Vec::new();
        for show_key in self.find_items_plex(query).await? {
            let mut season_key = None;
            self.plex_children(&show_key, |items| {
                season_key = season_key.take().or_else(|| {
                    items
                        .iter()
                        .find(|item| item.get("index").and_then(Value::as_i64) == Some(season))
                        .and_then(plex_rating_key)
                });
            })
            .await?;
            let Some(season_key) = season_key else {
                continue;
            };
            self.plex_children(&season_key, |items| {
                episodes.extend(episode_numbers(
                    items,
                    season,
                    "parentIndex",
                    "index",
                    |item| {
                        item.get("Media")
                            .and_then(Value::as_array)
                            .is_some_and(Vec::is_empty)
                    },
                ));
            })
            .await?;
        }
        Ok(episodes)
    }

    async fn plex_children(
        &self,
        rating_key: &str,
        visit: impl FnMut(&[Value]),
    ) -> Result<(), ClientError> {
        self.each_page(
            |start| {
                let mut url = self.endpoint(&format!("/library/metadata/{rating_key}/children"))?;
                url.query_pairs_mut()
                    .append_pair("X-Plex-Container-Start", &start.to_string())
                    .append_pair("X-Plex-Container-Size", &EPISODE_PAGE_SIZE.to_string());
                Ok(url)
            },
            |value| plex_metadata(plex_container(value)?.get("Metadata")),
            visit,
        )
        .await
    }

    /// 按实际返回的条数往后翻，读到空页或又给了同一页就停；服务器报的总数不一定准，不看。
    async fn each_page(
        &self,
        url_for: impl Fn(usize) -> Result<Url, ClientError>,
        items_of: impl Fn(&Value) -> Result<&[Value], ClientError>,
        mut visit: impl FnMut(&[Value]),
    ) -> Result<(), ClientError> {
        let mut start = 0;
        let mut previous_first = None;
        for _ in 0..MAX_LIBRARY_PAGES {
            let value = self.get_json(&url_for(start)?).await?;
            let items = items_of(&value)?;
            if items.is_empty() || items.first() == previous_first.as_ref() {
                return Ok(());
            }
            visit(items);
            start += items.len();
            previous_first = items.first().cloned();
        }
        Err(ClientError::InvalidResponse(format!(
            "{} keeps returning more pages",
            self.kind
        )))
    }
}

fn plex_rating_key(item: &Value) -> Option<String> {
    item.get("ratingKey").and_then(|value| {
        value
            .as_str()
            .map(str::to_owned)
            .or_else(|| value.as_i64().map(|id| id.to_string()))
    })
}

fn plex_fallback_allowed(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::NotFound(_)
            | ClientError::Status {
                status: 400 | 404 | 405,
                ..
            }
    )
}

fn plex_container(value: &Value) -> Result<&serde_json::Map<String, Value>, ClientError> {
    value
        .get("MediaContainer")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ClientError::InvalidResponse("plex response is missing MediaContainer".to_owned())
        })
}

/// Plex 的 `Metadata` 只有缺字段时才是空；存在但不是数组是协议错误。
fn plex_metadata(metadata: Option<&Value>) -> Result<&[Value], ClientError> {
    match metadata {
        None => Ok(&[]),
        Some(items) => items.as_array().map(Vec::as_slice).ok_or_else(|| {
            ClientError::InvalidResponse("plex Metadata is not an array".to_owned())
        }),
    }
}

fn normalize_title(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn emby_item_type_matches(item: &Value, media_type: MediaType) -> bool {
    let expected = match media_type {
        MediaType::Movie => "movie",
        MediaType::Tv => "series",
        _ => return false,
    };
    item.get("Type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case(expected))
}

struct Candidate<'a> {
    id: String,
    title: Option<&'a str>,
    year: Option<i64>,
    tmdb_ids: Vec<&'a str>,
}

/// 判存规则唯一实现：有条目带目标 TMDB 编号就只认这些；一个都没有才按标题（+年份）找，
/// 带其他 TMDB 编号的是另一部。`title_fallback` 为 false 时只认编号：服务端可能忽略
/// 编号过滤，返回的同名条目不能当成命中。
fn select_matches(
    query: &MediaLibraryQuery,
    candidates: Vec<Candidate<'_>>,
    title_fallback: bool,
) -> Vec<String> {
    let target = query.tmdb_id();
    let title = normalize_title(&query.title);
    let (mut by_id, mut by_title) = (Vec::new(), Vec::new());
    for candidate in candidates {
        if target.is_some_and(|target| candidate.tmdb_ids.contains(&target)) {
            by_id.push(candidate.id);
        } else if (target.is_none() || candidate.tmdb_ids.iter().all(|id| id.trim().is_empty()))
            && candidate.title.map(normalize_title).as_ref() == Some(&title)
            && query.year.is_none_or(|year| candidate.year == Some(year))
        {
            by_title.push(candidate.id);
        }
    }
    let mut ids = if by_id.is_empty() && title_fallback {
        by_title
    } else {
        by_id
    };
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn emby_candidates<'a>(items: &'a [Value], media_type: MediaType) -> Vec<Candidate<'a>> {
    items
        .iter()
        .filter(|item| emby_item_type_matches(item, media_type))
        .filter_map(|item| {
            let id = item.get("Id").and_then(Value::as_str)?.to_owned();
            let tmdb_ids = item
                .get("ProviderIds")
                .and_then(Value::as_object)
                .map(|providers| {
                    providers
                        .iter()
                        .filter(|(key, _)| key.eq_ignore_ascii_case("tmdb"))
                        .filter_map(|(_, value)| value.as_str())
                        .collect()
                })
                .unwrap_or_default();
            Some(Candidate {
                id,
                title: item.get("Name").and_then(Value::as_str),
                year: item.get("ProductionYear").and_then(Value::as_i64),
                tmdb_ids,
            })
        })
        .collect()
}

fn plex_item_type_matches(item: &Value, media_type: MediaType) -> bool {
    let Some(kind) = item.get("type").and_then(Value::as_str) else {
        return false;
    };
    match media_type {
        MediaType::Movie => kind.eq_ignore_ascii_case("movie"),
        MediaType::Tv => kind.eq_ignore_ascii_case("show") || kind.eq_ignore_ascii_case("series"),
        _ => false,
    }
}

fn plex_tmdb_id(guid: &str) -> Option<&str> {
    let trimmed = guid.split('?').next().unwrap_or(guid);
    trimmed
        .strip_prefix("tmdb://")
        .or_else(|| trimmed.strip_prefix("com.plexapp.agents.themoviedb://"))
}

fn plex_tmdb_ids(item: &Value) -> Vec<&str> {
    let mut ids = Vec::new();
    if let Some(guid) = item.get("guid").and_then(Value::as_str) {
        ids.extend(plex_tmdb_id(guid));
    }
    if let Some(guids) = item.get("Guid").and_then(Value::as_array) {
        for guid in guids {
            if let Some(id) = guid.get("id").and_then(Value::as_str) {
                ids.extend(plex_tmdb_id(id));
            }
        }
    }
    ids
}

fn plex_candidates<'a>(
    items: impl IntoIterator<Item = &'a Value>,
    media_type: MediaType,
) -> Vec<Candidate<'a>> {
    items
        .into_iter()
        .filter(|item| plex_item_type_matches(item, media_type))
        .filter_map(|item| {
            Some(Candidate {
                id: plex_rating_key(item)?,
                title: item.get("title").and_then(Value::as_str),
                year: item.get("year").and_then(Value::as_i64),
                tmdb_ids: plex_tmdb_ids(item),
            })
        })
        .collect()
}

fn plex_find_items(value: &Value, query: &MediaLibraryQuery) -> Result<Vec<String>, ClientError> {
    let container = plex_container(value)?;
    let mut items: Vec<&Value> = plex_metadata(container.get("Metadata"))?.iter().collect();
    for hub in container
        .get("Hub")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        items.extend(plex_metadata(hub.get("Metadata"))?);
    }
    Ok(select_matches(
        query,
        plex_candidates(items, query.media_type),
        true,
    ))
}

/// 分集条目里的集号：只留指定季、有文件的（缺季号的分不清归属，不算），一个文件含多集时
/// 展开，升序去重。`IndexNumberEnd` 只有 Emby / Jellyfin 有，
/// 比开始集号小（含 0）时当作没有。
fn episode_numbers(
    items: &[Value],
    season: i64,
    season_field: &str,
    index_field: &str,
    has_no_file: impl Fn(&Value) -> bool,
) -> Vec<u32> {
    let number = |item: &Value, field: &str| item.get(field).and_then(Value::as_i64);
    let mut found = vec![false; MAX_EPISODE_NUMBER as usize + 1];
    for item in items {
        if number(item, season_field) != Some(season) || has_no_file(item) {
            continue;
        }
        let Some(start) =
            number(item, index_field).filter(|start| (1..=MAX_EPISODE_NUMBER).contains(start))
        else {
            continue;
        };
        let end = number(item, "IndexNumberEnd")
            .filter(|end| *end >= start)
            .unwrap_or(start)
            .min(MAX_EPISODE_NUMBER);
        found[start as usize..=end as usize].fill(true);
    }
    (0..)
        .zip(found)
        .filter_map(|(episode, hit)| hit.then_some(episode))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_episode_file_expansion_is_bounded() {
        let items: Vec<Value> = (0..5_000)
            .map(|_| {
                serde_json::json!({
                    "ParentIndexNumber": 1,
                    "IndexNumber": 1,
                    "IndexNumberEnd": 10_000,
                    "LocationType": "FileSystem"
                })
            })
            .collect();
        let started = std::time::Instant::now();
        let episodes = episode_numbers(&items, 1, "ParentIndexNumber", "IndexNumber", |_| false);
        let elapsed = started.elapsed();
        assert_eq!(
            episodes,
            (1..=MAX_EPISODE_NUMBER as u32).collect::<Vec<u32>>()
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "expansion must stop at {MAX_EPISODE_NUMBER}, took {elapsed:?}"
        );
    }
}
