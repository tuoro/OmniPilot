//! 音乐刮削客户端：MusicBrainz（严格 1 req/s）与 TheAudioDB（凭据指纹隔离缓存）。

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use moka::future::Cache;
use omni_clients::{HttpClient, ProviderKind, SingleFlight, SingleFlightError};
use omni_storage::MetadataCacheRepo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::error::MusicError;

/// MusicBrainz 规范 User-Agent。
pub const MUSICBRAINZ_USER_AGENT: &str = "OmniPilot/0.1 (+https://github.com/tuoro/OmniPilot)";
/// MusicBrainz 两次请求之间的最小间隔（严格 1 req/s）。
pub const MUSICBRAINZ_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// 音乐刮削 L1 缓存最大条目数。
pub const MUSIC_CACHE_MAX_ENTRIES: u64 = 512;
/// 音乐刮削缓存 TTL。
pub const MUSIC_CACHE_TTL: Duration = Duration::from_secs(600);
/// 缓存 TTL 的 Unix 秒形式。
pub const MUSIC_CACHE_TTL_SECS: u64 = 600;
/// TheAudioDB 默认免费 API Key。
pub const THEAUDIODB_DEFAULT_KEY: &str = "2";
/// MusicBrainz 限流等待队列最多容纳的等待请求数。
pub const MUSICBRAINZ_MAX_WAITERS: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_QUERY_CHARS: usize = 256;
const MAX_LIMIT: u32 = 50;

/// 校验音乐刮削 base URL：拒绝非法 URL、userinfo/query/fragment，以及生产模式下
/// 的私网/环回/本地主机字面地址。域名解析结果在每次外部请求时再次校验并固定。
pub fn validate_music_base_url(raw: &str, allow_private_network: bool) -> Result<(), MusicError> {
    omni_clients::validate_base_url(raw)
        .map_err(|error| MusicError::InvalidInput(error.to_string()))?;
    if allow_private_network {
        return Ok(());
    }
    let url = Url::parse(raw.trim())
        .map_err(|error| MusicError::InvalidInput(format!("invalid music base url: {error}")))?;
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            if omni_clients::is_public_ip(std::net::IpAddr::V4(ip)) {
                Ok(())
            } else {
                Err(MusicError::InvalidInput(
                    "music base url must use a public address".to_owned(),
                ))
            }
        }
        Some(Host::Ipv6(ip)) => {
            if omni_clients::is_public_ip(std::net::IpAddr::V6(ip)) {
                Ok(())
            } else {
                Err(MusicError::InvalidInput(
                    "music base url must use a public address".to_owned(),
                ))
            }
        }
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
                Err(MusicError::InvalidInput(
                    "music base url must not target a local host".to_owned(),
                ))
            } else {
                Ok(())
            }
        }
        None => Err(MusicError::InvalidInput(
            "music base url must include a host".to_owned(),
        )),
    }
}

/// 音乐搜索类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicSearchKind {
    /// 录音（单曲）。
    Recording,
    /// 发行版（专辑）。
    Release,
    /// 艺术家。
    Artist,
}

impl MusicSearchKind {
    /// 全部类型。
    pub const ALL: [Self; 3] = [Self::Recording, Self::Release, Self::Artist];

    /// 稳定字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Release => "release",
            Self::Artist => "artist",
        }
    }
}

impl std::fmt::Display for MusicSearchKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for MusicSearchKind {
    type Err = MusicError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| {
                MusicError::InvalidInput("kind must be recording, release or artist".to_owned())
            })
    }
}

/// 归一化音乐搜索结果项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicSearchItem {
    /// MusicBrainz ID。
    pub mbid: String,
    /// 标题/名称。
    pub title: String,
    /// 艺术家。
    pub artist: Option<String>,
    /// 专辑/发行版。
    pub album: Option<String>,
    /// 年份。
    pub year: Option<i32>,
    /// 时长（秒）。
    pub duration_secs: Option<u64>,
    /// 相关度分数。
    pub score: Option<f64>,
    /// 结果类型。
    pub kind: String,
}

/// 归一化音乐搜索响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicSearchResponse {
    /// 数据源名称。
    pub source: String,
    /// 搜索类型。
    pub kind: String,
    /// 原始查询。
    pub query: String,
    /// 命中总数（可能大于本次返回条数）。
    pub total: usize,
    /// 结果列表。
    pub items: Vec<MusicSearchItem>,
}

/// 发行版曲目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicReleaseTrack {
    /// 录音 MBID。
    pub id: Option<String>,
    /// 曲目标题。
    pub title: String,
    /// 曲目艺术家。
    pub artist: Option<String>,
    /// 曲目编号。
    pub number: Option<String>,
    /// 碟内位置。
    pub position: Option<String>,
    /// 时长（秒）。
    pub duration_secs: Option<u64>,
}

/// 归一化发行版详情。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicRelease {
    /// 发行版 MBID。
    pub mbid: String,
    /// 标题。
    pub title: String,
    /// 艺术家。
    pub artist: Option<String>,
    /// 发行日期。
    pub date: Option<String>,
    /// 状态。
    pub status: Option<String>,
    /// 国家/地区。
    pub country: Option<String>,
    /// 厂牌列表。
    pub labels: Vec<String>,
    /// 曲目列表。
    pub tracks: Vec<MusicReleaseTrack>,
}

/// TheAudioDB 艺术家。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDbArtist {
    /// 艺术家 ID。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 国家。
    pub country: Option<String>,
    /// 流派。
    pub genre: Option<String>,
    /// 简介（有界截断）。
    pub biography: Option<String>,
}

/// TheAudioDB 专辑。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDbAlbum {
    /// 专辑 ID。
    pub id: String,
    /// 标题。
    pub title: String,
    /// 艺术家。
    pub artist: Option<String>,
    /// 年份。
    pub year: Option<String>,
    /// 流派。
    pub genre: Option<String>,
    /// 简介（有界截断）。
    pub description: Option<String>,
}

fn hash16(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut output = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn validate_query(raw: &str) -> Result<String, MusicError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_QUERY_CHARS {
        return Err(MusicError::InvalidInput(format!(
            "query must be 1..={MAX_QUERY_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MusicError::InvalidInput(
            "query must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_mbid(raw: &str) -> Result<(), MusicError> {
    let trimmed = raw.trim();
    if trimmed.len() != 36
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        || trimmed.bytes().filter(|byte| *byte == b'-').count() != 4
    {
        return Err(MusicError::InvalidInput(
            "mbid must be a UUID-formatted MusicBrainz identifier".to_owned(),
        ));
    }
    Ok(())
}

fn value_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn artist_credit(value: &Value) -> Option<String> {
    let credits = value.get("artist-credit")?.as_array()?;
    let mut joined = String::new();
    for credit in credits {
        let name = credit.get("name").and_then(Value::as_str)?;
        joined.push_str(name);
        if let Some(joinphrase) = credit.get("joinphrase").and_then(Value::as_str) {
            joined.push_str(joinphrase);
        }
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn parse_score(value: &Value) -> Option<f64> {
    value
        .get("score")
        .and_then(|score| {
            score
                .as_f64()
                .or_else(|| score.as_str().and_then(|text| text.parse::<f64>().ok()))
        })
        .filter(|score| score.is_finite())
}

fn parse_year(value: &Value) -> Option<i32> {
    let raw = value_string(value, "date")?;
    let year = raw.get(..4)?.parse::<i32>().ok()?;
    (1000..=9999).contains(&year).then_some(year)
}

fn parse_duration_ms(value: &Value) -> Option<u64> {
    value
        .get("length")
        .and_then(Value::as_u64)
        .map(|millis| millis / 1000)
}

fn parse_recording(value: &Value) -> Option<MusicSearchItem> {
    let mbid = value_string(value, "id")?;
    let title = value_string(value, "title")?;
    let releases = value.get("releases").and_then(Value::as_array);
    let first_release = releases.and_then(|items| items.first());
    let album = first_release.and_then(|release| value_string(release, "title"));
    let year = first_release.and_then(parse_year);
    Some(MusicSearchItem {
        mbid,
        title,
        artist: artist_credit(value),
        album,
        year,
        duration_secs: parse_duration_ms(value),
        score: parse_score(value),
        kind: "recording".to_owned(),
    })
}

fn parse_release_item(value: &Value) -> Option<MusicSearchItem> {
    Some(MusicSearchItem {
        mbid: value_string(value, "id")?,
        title: value_string(value, "title")?,
        artist: artist_credit(value),
        album: None,
        year: parse_year(value),
        duration_secs: None,
        score: parse_score(value),
        kind: "release".to_owned(),
    })
}

fn parse_artist_item(value: &Value) -> Option<MusicSearchItem> {
    Some(MusicSearchItem {
        mbid: value_string(value, "id")?,
        title: value_string(value, "name")?,
        artist: None,
        album: None,
        year: None,
        duration_secs: None,
        score: parse_score(value),
        kind: "artist".to_owned(),
    })
}

fn parse_search_response(
    value: &Value,
    kind: MusicSearchKind,
    query: &str,
    limit: u32,
) -> MusicSearchResponse {
    let key = match kind {
        MusicSearchKind::Recording => "recordings",
        MusicSearchKind::Release => "releases",
        MusicSearchKind::Artist => "artists",
    };
    let raw_items = value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let items: Vec<MusicSearchItem> = raw_items
        .iter()
        .filter_map(|item| match kind {
            MusicSearchKind::Recording => parse_recording(item),
            MusicSearchKind::Release => parse_release_item(item),
            MusicSearchKind::Artist => parse_artist_item(item),
        })
        .take(limit as usize)
        .collect();
    let total = value
        .get("count")
        .and_then(Value::as_u64)
        .map(|count| usize::try_from(count).unwrap_or(usize::MAX))
        .unwrap_or(items.len());
    MusicSearchResponse {
        source: "musicbrainz".to_owned(),
        kind: kind.as_str().to_owned(),
        query: query.to_owned(),
        total: total.max(items.len()),
        items,
    }
}

fn parse_release(value: &Value) -> Option<MusicRelease> {
    let mbid = value_string(value, "id")?;
    let title = value_string(value, "title")?;
    let labels = value
        .get("label-info")
        .and_then(Value::as_array)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|label| {
                    label
                        .get("label")
                        .and_then(|label| value_string(label, "name"))
                        .or_else(|| value_string(label, "catalog-number"))
                })
                .take(32)
                .collect()
        })
        .unwrap_or_default();
    let mut tracks = Vec::new();
    if let Some(media) = value.get("media").and_then(Value::as_array) {
        for medium in media {
            if let Some(medium_tracks) = medium.get("tracks").and_then(Value::as_array) {
                for track in medium_tracks {
                    if tracks.len() >= 500 {
                        break;
                    }
                    let Some(track_title) = value_string(track, "title") else {
                        continue;
                    };
                    tracks.push(MusicReleaseTrack {
                        id: value_string(track, "id"),
                        title: track_title,
                        artist: artist_credit(track).or_else(|| artist_credit(value)),
                        number: value_string(track, "number"),
                        position: track
                            .get("position")
                            .and_then(Value::as_u64)
                            .map(|position| position.to_string()),
                        duration_secs: parse_duration_ms(track),
                    });
                }
            }
        }
    }
    Some(MusicRelease {
        mbid,
        title,
        artist: artist_credit(value),
        date: value_string(value, "date"),
        status: value_string(value, "status"),
        country: value_string(value, "country"),
        labels,
        tracks,
    })
}

/// MusicBrainz 客户端（严格 1 req/s、4 MiB 上限、有界 L1/L2 缓存）。
#[derive(Clone)]
pub struct MusicBrainzClient {
    http: HttpClient,
    base_url: String,
    cache_l1: Cache<String, Value>,
    cache_l2: MetadataCacheRepo,
    next_request: Arc<Mutex<Instant>>,
    wait_slots: Arc<Semaphore>,
    flights: SingleFlight<String, Value>,
    min_interval: Duration,
    allow_private_network: Arc<AtomicBool>,
}

impl MusicBrainzClient {
    /// 创建客户端；`base_url` 通常为 `https://musicbrainz.org/ws/2`。
    ///
    /// 该底层构造器默认放行本地 mock 地址（仅测试/嵌入式使用）；服务端通过
    /// [`crate::MusicService`] 使用生产策略（默认拒绝私网/环回）。
    #[must_use]
    pub fn new(http: HttpClient, base_url: String, cache_l2: MetadataCacheRepo) -> Self {
        Self::new_with_policy(http, base_url, cache_l2, Arc::new(AtomicBool::new(true)))
    }

    /// 以显式网络策略创建客户端。
    #[must_use]
    pub fn new_with_policy(
        http: HttpClient,
        base_url: String,
        cache_l2: MetadataCacheRepo,
        allow_private_network: Arc<AtomicBool>,
    ) -> Self {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            cache_l1: Cache::builder()
                .max_capacity(MUSIC_CACHE_MAX_ENTRIES)
                .time_to_live(MUSIC_CACHE_TTL)
                .build(),
            cache_l2,
            next_request: Arc::new(Mutex::new(
                Instant::now()
                    .checked_sub(MUSICBRAINZ_MIN_INTERVAL)
                    .unwrap_or_else(Instant::now),
            )),
            wait_slots: Arc::new(Semaphore::new(MUSICBRAINZ_MAX_WAITERS)),
            flights: SingleFlight::new(),
            min_interval: MUSICBRAINZ_MIN_INTERVAL,
            allow_private_network,
        }
    }

    /// 仅用于单元测试注入更短间隔；生产默认严格 1 秒。
    #[doc(hidden)]
    #[must_use]
    pub fn with_min_interval(mut self, interval: Duration) -> Self {
        self.min_interval = interval;
        self
    }

    async fn fetch_json(
        &self,
        cache_key: String,
        url: Url,
        secrets: &[&str],
    ) -> Result<Value, MusicError> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        if let Some(value) = self.cache_l1.get(&cache_key).await {
            return Ok(value);
        }
        if let Ok(Some((payload, _))) = self.cache_l2.get(&cache_key).await {
            if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                self.cache_l1.insert(cache_key.clone(), value.clone()).await;
                return Ok(value);
            }
        }
        let owned_secrets: Vec<String> = secrets.iter().map(|value| (*value).to_owned()).collect();
        let loader_key = cache_key.clone();
        let inner_key = loader_key.clone();
        let loader_url = url.clone();
        let flight = self.flights.run(loader_key, || async move {
            self.fetch_json_leader(inner_key, loader_url, &owned_secrets, deadline)
                .await
        });
        let outcome = tokio::time::timeout_at(deadline, flight).await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(SingleFlightError::Loader(error))) => Err(error),
            Err(_) => Err(MusicError::RateLimited(
                "musicbrainz request timed out while waiting for shared query".to_owned(),
            )),
        }
    }

    async fn fetch_json_leader(
        &self,
        cache_key: String,
        url: Url,
        secrets: &[String],
        deadline: Instant,
    ) -> Result<Value, MusicError> {
        // 成为 leader 后再次检查缓存，覆盖“上一个 leader 刚写完缓存并移除在途项”的窗口。
        if let Some(value) = self.cache_l1.get(&cache_key).await {
            return Ok(value);
        }
        if let Ok(Some((payload, _))) = self.cache_l2.get(&cache_key).await {
            if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                self.cache_l1.insert(cache_key.clone(), value.clone()).await;
                return Ok(value);
            }
        }
        self.reserve_request_slot(deadline).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(MusicError::RateLimited(
                "musicbrainz request deadline exceeded before sending".to_owned(),
            ));
        }
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let value = self
            .http
            .get_json_external(
                ProviderKind::MusicBrainz,
                "musicbrainz",
                &url,
                &[
                    ("User-Agent", MUSICBRAINZ_USER_AGENT),
                    ("Accept", "application/json"),
                ],
                remaining,
                &secret_refs,
                self.allow_private_network.load(Ordering::Relaxed),
            )
            .await
            .map_err(|error| match error {
                omni_clients::ClientError::Timeout(_) => {
                    MusicError::RateLimited("musicbrainz request deadline exceeded".to_owned())
                }
                other => MusicError::Scrape(other.redact_secrets(&secret_refs).to_string()),
            })?;
        self.cache_l1.insert(cache_key.clone(), value.clone()).await;
        if let Ok(payload) = serde_json::to_string(&value) {
            let _ = self
                .cache_l2
                .put(&cache_key, &payload, MUSIC_CACHE_TTL)
                .await;
        }
        Ok(value)
    }

    async fn reserve_request_slot(&self, deadline: Instant) -> Result<(), MusicError> {
        let wait_permit = Arc::clone(&self.wait_slots)
            .try_acquire_owned()
            .map_err(|_| MusicError::RateLimited("musicbrainz request queue is full".to_owned()))?;
        let slot = {
            let mut next = self.next_request.lock().await;
            let now = Instant::now();
            let slot = if *next > now { *next } else { now };
            if slot >= deadline {
                return Err(MusicError::RateLimited(
                    "musicbrainz request queue wait exceeded timeout".to_owned(),
                ));
            }
            *next = slot + self.min_interval;
            slot
        };
        if slot > Instant::now() {
            tokio::time::timeout_at(deadline, tokio::time::sleep_until(slot))
                .await
                .map_err(|_| {
                    MusicError::RateLimited(
                        "musicbrainz request queue wait exceeded timeout".to_owned(),
                    )
                })?;
        }
        drop(wait_permit);
        Ok(())
    }

    fn endpoint(&self, path: &str) -> Result<Url, MusicError> {
        let base = format!("{}/{path}", self.base_url);
        Url::parse(&base)
            .map_err(|error| MusicError::Scrape(format!("invalid musicbrainz base url: {error}")))
    }

    /// 搜索录音/发行版/艺术家。
    pub async fn search(
        &self,
        query: &str,
        kind: MusicSearchKind,
        limit: u32,
    ) -> Result<MusicSearchResponse, MusicError> {
        let query = validate_query(query)?;
        let limit = limit.clamp(1, MAX_LIMIT);
        let mut url = self.endpoint(&format!("{}/", kind.as_str()))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("query", &query);
            pairs.append_pair("fmt", "json");
            pairs.append_pair("limit", &limit.to_string());
        }
        let cache_key = format!(
            "mb:{}:{limit}:{}:{}",
            kind.as_str(),
            hash16(&self.base_url),
            hash16(&query)
        );
        let value = self.fetch_json(cache_key, url, &[]).await?;
        Ok(parse_search_response(&value, kind, &query, limit))
    }

    /// 搜索录音（默认）。
    pub async fn search_recordings(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<MusicSearchResponse, MusicError> {
        self.search(query, MusicSearchKind::Recording, limit).await
    }

    /// 获取发行版详情（含曲目）。
    pub async fn release(&self, mbid: &str) -> Result<MusicRelease, MusicError> {
        validate_mbid(mbid)?;
        let mbid = mbid.trim();
        let mut url = self.endpoint(&format!("release/{mbid}"))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("inc", "recordings+artist-credits+labels");
            pairs.append_pair("fmt", "json");
        }
        let cache_key = format!("mb:release:{}:{mbid}", hash16(&self.base_url));
        let value = self.fetch_json(cache_key, url, &[]).await?;
        parse_release(&value).ok_or_else(|| {
            MusicError::Scrape("musicbrainz release response is missing required fields".to_owned())
        })
    }
}

/// TheAudioDB 客户端；缓存键包含 API Key 指纹，隔离不同凭据的缓存结果。
#[derive(Clone)]
pub struct TheAudioDbClient {
    http: HttpClient,
    base_url: String,
    api_key: Zeroizing<String>,
    fingerprint: String,
    cache_l1: Cache<String, Value>,
    cache_l2: MetadataCacheRepo,
    allow_private_network: Arc<AtomicBool>,
}

impl TheAudioDbClient {
    /// 创建客户端；空 API Key 回退到免费 Key `"2"`。
    ///
    /// 该底层构造器默认放行本地 mock 地址（仅测试/嵌入式使用）；服务端通过
    /// [`crate::MusicService`] 使用生产策略（默认拒绝私网/环回）。
    #[must_use]
    pub fn new(
        http: HttpClient,
        base_url: String,
        api_key: Option<String>,
        cache_l2: MetadataCacheRepo,
    ) -> Self {
        Self::new_with_policy(
            http,
            base_url,
            api_key,
            cache_l2,
            Arc::new(AtomicBool::new(true)),
        )
    }

    /// 以显式网络策略创建客户端。
    #[must_use]
    pub fn new_with_policy(
        http: HttpClient,
        base_url: String,
        api_key: Option<String>,
        cache_l2: MetadataCacheRepo,
        allow_private_network: Arc<AtomicBool>,
    ) -> Self {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        let key = api_key
            .filter(|key| !key.trim().is_empty())
            .unwrap_or_else(|| THEAUDIODB_DEFAULT_KEY.to_owned());
        let fingerprint = hash16(&key);
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: Zeroizing::new(key),
            fingerprint,
            cache_l1: Cache::builder()
                .max_capacity(MUSIC_CACHE_MAX_ENTRIES)
                .time_to_live(MUSIC_CACHE_TTL)
                .build(),
            cache_l2,
            allow_private_network,
        }
    }

    /// 当前凭据指纹（SHA-256 前 8 字节十六进制，不泄露密钥）。
    #[must_use]
    pub fn credential_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn endpoint(&self, file: &str, params: &[(&str, &str)]) -> Result<Url, MusicError> {
        let mut url = Url::parse(&format!("{}/", self.base_url))
            .map_err(|error| MusicError::Scrape(format!("invalid theaudiodb base url: {error}")))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|()| MusicError::Scrape("invalid theaudiodb base url".to_owned()))?;
            segments.pop_if_empty();
            segments.push(self.api_key.as_str());
            segments.push(file);
        }
        {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in params {
                pairs.append_pair(name, value);
            }
        }
        Ok(url)
    }

    async fn fetch_json(&self, endpoint: &str, key: &str, url: Url) -> Result<Value, MusicError> {
        let cache_key = format!(
            "audiodb:{}:{}:{endpoint}:{}",
            self.fingerprint,
            hash16(&self.base_url),
            hash16(key)
        );
        if let Some(value) = self.cache_l1.get(&cache_key).await {
            return Ok(value);
        }
        if let Ok(Some((payload, _))) = self.cache_l2.get(&cache_key).await {
            if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                self.cache_l1.insert(cache_key.clone(), value.clone()).await;
                return Ok(value);
            }
        }
        let secrets = [self.api_key.as_str()];
        let value = self
            .http
            .get_json_external(
                ProviderKind::AudioDb,
                "theaudiodb",
                &url,
                &[("Accept", "application/json")],
                REQUEST_TIMEOUT,
                &secrets,
                self.allow_private_network.load(Ordering::Relaxed),
            )
            .await
            .map_err(|error| MusicError::Scrape(error.redact_secrets(&secrets).to_string()))?;
        self.cache_l1.insert(cache_key.clone(), value.clone()).await;
        if let Ok(payload) = serde_json::to_string(&value) {
            let _ = self
                .cache_l2
                .put(&cache_key, &payload, MUSIC_CACHE_TTL)
                .await;
        }
        Ok(value)
    }

    /// 搜索艺术家。
    pub async fn search_artist(&self, name: &str) -> Result<Vec<AudioDbArtist>, MusicError> {
        let query = validate_query(name)?;
        let url = self.endpoint("search.php", &[("s", &query)])?;
        let value = self.fetch_json("search", &query, url).await?;
        Ok(parse_audiodb_artists(&value))
    }

    /// 搜索专辑。
    pub async fn search_album(&self, name: &str) -> Result<Vec<AudioDbAlbum>, MusicError> {
        let query = validate_query(name)?;
        let url = self.endpoint("searchalbum.php", &[("s", &query)])?;
        let value = self.fetch_json("searchalbum", &query, url).await?;
        Ok(parse_audiodb_albums(&value))
    }

    /// 按 ID 查询专辑。
    pub async fn lookup_album(&self, id: &str) -> Result<Option<AudioDbAlbum>, MusicError> {
        let id = validate_query(id)?;
        let url = self.endpoint("lookup.php", &[("i", &id)])?;
        let value = self.fetch_json("lookup", &id, url).await?;
        Ok(parse_audiodb_albums(&value).into_iter().next())
    }
}

fn bounded_text(value: &Value, key: &str, max_chars: usize) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(max_chars).collect())
}

fn parse_audiodb_artists(value: &Value) -> Vec<AudioDbArtist> {
    value
        .get("artists")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = value_string(item, "idArtist")?;
                    let name = value_string(item, "strArtist")?;
                    Some(AudioDbArtist {
                        id,
                        name,
                        country: bounded_text(item, "strCountry", 128),
                        genre: bounded_text(item, "strGenre", 128),
                        biography: bounded_text(item, "strBiographyEN", 500),
                    })
                })
                .take(20)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_audiodb_albums(value: &Value) -> Vec<AudioDbAlbum> {
    value
        .get("album")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = value_string(item, "idAlbum")?;
                    let title = value_string(item, "strAlbum")?;
                    Some(AudioDbAlbum {
                        id,
                        title,
                        artist: bounded_text(item, "strArtist", 256),
                        year: bounded_text(item, "intYearReleased", 16),
                        genre: bounded_text(item, "strGenre", 128),
                        description: bounded_text(item, "strDescriptionEN", 500),
                    })
                })
                .take(20)
                .collect()
        })
        .unwrap_or_default()
}
