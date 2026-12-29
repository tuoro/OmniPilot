//! 搜索缓存：最近搜索上下文缓存与站点种子缓存。
//!
//! 两个缓存都用内部 `Mutex` 实现有界、精确计重的内存结构（不使用 `moka`）：
//! 写满时按 FIFO 淘汰、TTL 过期清理、硬条目上限与字节预算在锁内一次完成，
//! 并发写入下条目数与字节权重都不会越界。

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omni_clients::MediaInfo;
use omni_core::MediaType;
use omni_meta::MetaInfo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::search::dedup::{hex_encode, torrent_domain};
use crate::search::types::{SearchContext, SearchDiagnostics, TorrentInfo};

/// 最近搜索上下文缓存总字节上限（4 MiB，保守估算权重）。
const SEARCH_RESULT_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// 最近搜索上下文单条最大估算权重（256 KiB），超过则跳过写入并清除旧条目。
const SEARCH_RESULT_CACHE_MAX_ENTRY_BYTES: u64 = 256 * 1024;
/// 最近搜索上下文硬条目上限。
const SEARCH_RESULT_CACHE_MAX_ENTRIES: usize = 64;
/// 最近搜索上下文缓存 TTL（15 分钟）。
const SEARCH_RESULT_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
/// 单条权重下限（字节）。
const SEARCH_RESULT_MIN_WEIGHT: u64 = 1024;
/// 结果条目数超过该值时直接视为超大上下文，跳过写入并失效旧条目，
/// 避免为 500 条级结果先构造/序列化完整副本造成瞬时峰值。
const SEARCH_RESULT_MAX_RESULTS_FOR_CACHE: usize = 256;

/// 种子缓存总字节上限（4 MiB）。
const TORRENT_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// 种子缓存硬条目上限。
const TORRENT_CACHE_MAX_ENTRIES: u64 = 2000;
/// 种子缓存 TTL（1 小时）。
const TORRENT_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
/// `brief=true` 时描述保留的最大字符数。
const TORRENT_CACHE_BRIEF_CHARS: usize = 200;
/// 每条种子缓存除 JSON 载荷外的保守常驻开销下限（键、槽位、顺序队列）。
const TORRENT_CACHE_ENTRY_OVERHEAD: u64 = 1024;
/// 真实条目（载荷超过 400 字节）叠加的保守 moka/分配器/反序列化峰值开销。
const TORRENT_CACHE_LARGE_ENTRY_OVERHEAD: u64 = 131072;

/// 估算种子缓存条目的常驻权重：小条目用基础开销，真实条目叠加保守开销。
fn torrent_cache_weight(payload_len: usize) -> u64 {
    let overhead = if payload_len > 400 {
        TORRENT_CACHE_LARGE_ENTRY_OVERHEAD
    } else {
        TORRENT_CACHE_ENTRY_OVERHEAD
    };
    payload_len as u64 + overhead
}

/// 最近一次完整搜索的上下文（参数、结果、诊断）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchLastContext {
    /// 搜索请求参数 JSON。
    pub params: serde_json::Value,
    /// 搜索最终结果。
    pub results: Vec<SearchContext>,
    /// 完整诊断快照（未完成搜索时为 `None`）。
    pub diagnostics: Option<SearchDiagnostics>,
}

impl SearchLastContext {
    /// 空上下文：`params` 为 `{}`，无结果、无诊断。
    #[must_use]
    pub fn empty() -> Self {
        Self {
            params: serde_json::json!({}),
            results: Vec::new(),
            diagnostics: None,
        }
    }
}

struct SearchResultSlot {
    value: Arc<SearchLastContext>,
    weight: u64,
    generation: u64,
    expires_at: Instant,
}

struct SearchResultCacheInner {
    entries: HashMap<i64, SearchResultSlot>,
    order: VecDeque<(i64, u64)>,
    generation: u64,
    total_weight: u64,
    max_bytes: u64,
    max_entries: usize,
    max_entry_bytes: u64,
    ttl: Duration,
}

impl SearchResultCacheInner {
    fn purge_expired(&mut self, now: Instant) {
        let expired: Vec<i64> = self
            .entries
            .iter()
            .filter(|(_, slot)| slot.expires_at <= now)
            .map(|(user_id, _)| *user_id)
            .collect();
        for user_id in expired {
            self.remove_entry(user_id);
        }
    }

    fn remove_entry(&mut self, user_id: i64) -> bool {
        if let Some(slot) = self.entries.remove(&user_id) {
            self.total_weight = self.total_weight.saturating_sub(slot.weight);
            true
        } else {
            false
        }
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn compact_order(&mut self) {
        if self.order.len() <= self.entries.len().saturating_mul(2).saturating_add(64) {
            return;
        }
        let mut live: Vec<(i64, u64)> = self
            .entries
            .iter()
            .map(|(user_id, slot)| (*user_id, slot.generation))
            .collect();
        live.sort_by_key(|(_, generation)| *generation);
        self.order = live.into_iter().collect();
    }

    /// 淘汰最老的、不是 `keep` 的条目。返回是否淘汰了一条。
    fn evict_oldest_except(&mut self, keep: Option<i64>) -> bool {
        while let Some((user_id, generation)) = self.order.pop_front() {
            if Some(user_id) == keep {
                continue;
            }
            let matches = self
                .entries
                .get(&user_id)
                .is_some_and(|slot| slot.generation == generation);
            if matches {
                self.remove_entry(user_id);
                return true;
            }
        }
        false
    }

    fn insert_entry(
        &mut self,
        user_id: i64,
        value: Arc<SearchLastContext>,
        weight: u64,
        now: Instant,
    ) {
        let existing = self.entries.contains_key(&user_id);
        if existing {
            // 更新已有 key：先移除旧权重，绝不因条目上限淘汰无关条目。
            self.remove_entry(user_id);
        } else {
            while self.entries.len() >= self.max_entries {
                if !self.evict_oldest_except(Some(user_id)) {
                    break;
                }
            }
        }
        // 字节预算：必要时淘汰最老的其他条目。
        while self.total_weight.saturating_add(weight) > self.max_bytes {
            if !self.evict_oldest_except(Some(user_id)) {
                break;
            }
        }
        if self.total_weight.saturating_add(weight) > self.max_bytes {
            return;
        }
        let generation = self.next_generation();
        let expires_at = now + self.ttl;
        self.total_weight = self.total_weight.saturating_add(weight);
        self.entries.insert(
            user_id,
            SearchResultSlot {
                value,
                weight,
                generation,
                expires_at,
            },
        );
        self.order.push_back((user_id, generation));
        self.compact_order();
    }
}

/// 按用户隔离的最近搜索上下文缓存。
///
/// 权重为保守估算（结构体自身 + 每结果结构体 + JSON 堆开销 + 条目开销）× 2，
/// 单条最低 1024 B；总上限 4 MiB，硬条目上限 64，TTL 15 分钟。更新已有 key
/// 不会淘汰无关条目；单条超过上限时跳过并移除该用户旧条目。
#[derive(Clone)]
pub struct SearchResultCache {
    inner: Arc<Mutex<SearchResultCacheInner>>,
}

impl SearchResultCache {
    /// 使用默认上限（4 MiB / 单条 256 KiB / 64 条 / TTL 15 分钟）创建缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            SEARCH_RESULT_CACHE_MAX_BYTES,
            SEARCH_RESULT_CACHE_MAX_ENTRY_BYTES,
            SEARCH_RESULT_CACHE_MAX_ENTRIES,
            SEARCH_RESULT_CACHE_TTL,
        )
    }

    #[cfg(test)]
    fn with_config(max_bytes: u64, max_entry_bytes: u64, ttl: Duration) -> Self {
        Self::with_limits(
            max_bytes,
            max_entry_bytes,
            SEARCH_RESULT_CACHE_MAX_ENTRIES,
            ttl,
        )
    }

    fn with_limits(
        max_bytes: u64,
        max_entry_bytes: u64,
        max_entries: usize,
        ttl: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SearchResultCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                generation: 0,
                total_weight: 0,
                max_bytes,
                max_entries,
                max_entry_bytes,
                ttl,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SearchResultCacheInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 保存某用户的最近搜索上下文。
    ///
    /// 写入前按保守权重估算；超过单条或总上限时跳过，并移除该用户旧条目。
    pub fn store(&self, user_id: i64, context: SearchLastContext) {
        let now = Instant::now();
        let context = Arc::new(context);
        let weight = last_context_weight(&context);
        let mut inner = self.lock();
        inner.purge_expired(now);
        if context.results.len() > SEARCH_RESULT_MAX_RESULTS_FOR_CACHE {
            inner.remove_entry(user_id);
            return;
        }
        if weight > inner.max_entry_bytes || weight > inner.max_bytes {
            inner.remove_entry(user_id);
            return;
        }
        inner.insert_entry(user_id, context, weight, now);
    }

    /// 在克隆结果前估算并保存最近搜索上下文。
    ///
    /// 借用切片估算权重，超大时直接失效该用户旧条目并返回 `false`，避免为
    /// 500 条大结果额外克隆一份完整上下文造成瞬时内存峰值。
    #[must_use]
    pub fn store_parts(
        &self,
        user_id: i64,
        params: &serde_json::Value,
        results: &[SearchContext],
        diagnostics: &Option<SearchDiagnostics>,
    ) -> bool {
        let now = Instant::now();
        if results.len() > SEARCH_RESULT_MAX_RESULTS_FOR_CACHE {
            let mut inner = self.lock();
            inner.purge_expired(now);
            inner.remove_entry(user_id);
            return false;
        }
        let weight = last_context_weight_parts(params, results, diagnostics);
        if weight > SEARCH_RESULT_CACHE_MAX_ENTRY_BYTES || weight > SEARCH_RESULT_CACHE_MAX_BYTES {
            let mut inner = self.lock();
            inner.purge_expired(now);
            inner.remove_entry(user_id);
            return false;
        }
        let context = Arc::new(SearchLastContext {
            params: params.clone(),
            results: results.to_vec(),
            diagnostics: diagnostics.clone(),
        });
        let mut inner = self.lock();
        inner.purge_expired(now);
        if weight > inner.max_entry_bytes || weight > inner.max_bytes {
            inner.remove_entry(user_id);
            return false;
        }
        inner.insert_entry(user_id, context, weight, now);
        true
    }

    /// 读取某用户的最近搜索上下文（已过期或被淘汰时为 `None`）。
    #[must_use]
    pub fn get(&self, user_id: i64) -> Option<Arc<SearchLastContext>> {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner
            .entries
            .get(&user_id)
            .map(|slot| Arc::clone(&slot.value))
    }

    /// 删除某用户的最近搜索上下文，返回是否删除了条目。
    pub fn remove(&self, user_id: i64) -> bool {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner.remove_entry(user_id)
    }

    /// 当前条目数（清理过期条目后统计）。
    #[must_use]
    pub fn len(&self) -> u64 {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner.entries.len() as u64
    }

    /// 当前是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 当前加权字节数（清理过期条目后统计）。
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner.total_weight
    }
}

impl Default for SearchResultCache {
    fn default() -> Self {
        Self::new()
    }
}

/// 轻量字段长度上界估算最近搜索上下文权重；不进行 JSON 序列化。
fn string_bytes(value: &str) -> u64 {
    value.len() as u64 + 16
}

fn json_value_estimate(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => 16,
        serde_json::Value::String(text) => string_bytes(text),
        serde_json::Value::Array(items) => {
            24u64.saturating_add(items.iter().map(json_value_estimate).sum::<u64>())
        }
        serde_json::Value::Object(map) => 24u64.saturating_add(
            map.iter()
                .map(|(key, value)| string_bytes(key).saturating_add(json_value_estimate(value)))
                .sum::<u64>(),
        ),
    }
}

fn optional_string_bytes(value: &Option<String>) -> u64 {
    value.as_deref().map_or(0, string_bytes)
}

fn meta_info_estimate(meta: &MetaInfo) -> u64 {
    std::mem::size_of::<MetaInfo>() as u64
        + string_bytes(&meta.cn_name)
        + string_bytes(&meta.en_name)
        + string_bytes(&meta.name)
        + string_bytes(&meta.original_name)
        + string_bytes(&meta.title)
        + string_bytes(&meta.subtitle)
        + string_bytes(&meta.year)
        + string_bytes(&meta.part)
        + string_bytes(&meta.season)
        + string_bytes(&meta.episode)
        + string_bytes(&meta.season_episode)
        + string_bytes(&meta.resource_type)
        + string_bytes(&meta.resource_effect)
        + string_bytes(&meta.resource_pix)
        + string_bytes(&meta.video_encode)
        + string_bytes(&meta.audio_encode)
        + string_bytes(&meta.resource_team)
        + string_bytes(&meta.web_source)
        + optional_string_bytes(&meta.media_source)
        + optional_string_bytes(&meta.media_id)
        + (meta.season_list.len() + meta.episode_list.len()) as u64 * 8
        + meta
            .apply_words
            .iter()
            .map(|word| string_bytes(word))
            .sum::<u64>()
        + meta.trace.as_ref().map_or(0, |trace| {
            std::mem::size_of_val(trace) as u64
                + trace
                    .entries
                    .iter()
                    .map(|entry| {
                        std::mem::size_of_val(entry) as u64
                            + string_bytes(&entry.rule)
                            + string_bytes(&entry.token)
                            + string_bytes(&entry.field)
                    })
                    .sum::<u64>()
        })
}

fn media_info_estimate(info: &MediaInfo) -> u64 {
    std::mem::size_of::<MediaInfo>() as u64
        + string_bytes(&info.title)
        + optional_string_bytes(&info.original_title)
        + optional_string_bytes(&info.year)
        + optional_string_bytes(&info.douban_id)
        + optional_string_bytes(&info.imdb_id)
        + optional_string_bytes(&info.overview)
        + optional_string_bytes(&info.poster_path)
        + optional_string_bytes(&info.backdrop_path)
        + string_bytes(&info.source)
        + optional_string_bytes(&info.status)
        + optional_string_bytes(&info.tagline)
        + info
            .genres
            .iter()
            .map(|item| string_bytes(item))
            .sum::<u64>()
        + info
            .seasons
            .iter()
            .map(|season| {
                std::mem::size_of::<omni_clients::SeasonInfo>() as u64
                    + string_bytes(&season.name)
                    + optional_string_bytes(&season.overview)
                    + optional_string_bytes(&season.poster_path)
                    + optional_string_bytes(&season.air_date)
                    + season
                        .episodes
                        .iter()
                        .map(|episode| {
                            std::mem::size_of::<omni_clients::EpisodeInfo>() as u64
                                + string_bytes(&episode.name)
                                + optional_string_bytes(&episode.overview)
                                + optional_string_bytes(&episode.still_path)
                                + optional_string_bytes(&episode.air_date)
                                + optional_string_bytes(&episode.episode_type)
                        })
                        .sum::<u64>()
            })
            .sum::<u64>()
}

fn torrent_info_estimate(torrent: &TorrentInfo) -> u64 {
    std::mem::size_of::<TorrentInfo>() as u64
        + optional_string_bytes(&torrent.site_name)
        + optional_string_bytes(&torrent.title)
        + optional_string_bytes(&torrent.description)
        + optional_string_bytes(&torrent.media_source)
        + optional_string_bytes(&torrent.media_id)
        + optional_string_bytes(&torrent.enclosure)
        + optional_string_bytes(&torrent.page_url)
        + optional_string_bytes(&torrent.pubdate)
        + torrent
            .labels
            .iter()
            .map(|label| string_bytes(label))
            .sum::<u64>()
}

fn search_context_estimate(context: &SearchContext) -> u64 {
    std::mem::size_of::<SearchContext>() as u64
        + context.meta_info.as_deref().map_or(0, meta_info_estimate)
        + context.media_info.as_deref().map_or(0, media_info_estimate)
        + context
            .torrent_info
            .as_deref()
            .map_or(0, torrent_info_estimate)
        + string_bytes(&context.resource_source)
        + string_bytes(&context.match_source)
        + optional_string_bytes(&context.match_status)
        + optional_string_bytes(&context.match_reason)
        + context.score_breakdown.as_ref().map_or(0, |breakdown| {
            std::mem::size_of::<crate::search::types::ScoreBreakdown>() as u64
                + breakdown
                    .reasons
                    .iter()
                    .map(|reason| string_bytes(reason))
                    .sum::<u64>()
        })
}

fn diagnostics_estimate(diagnostics: &Option<SearchDiagnostics>) -> u64 {
    let Some(diagnostics) = diagnostics else {
        return 0;
    };
    std::mem::size_of::<SearchDiagnostics>() as u64
        + string_bytes(&diagnostics.search_id)
        + string_bytes(&diagnostics.scope)
        + diagnostics
            .searched_sites
            .iter()
            .map(|site| {
                std::mem::size_of_val(site) as u64
                    + string_bytes(&site.site_name)
                    + string_bytes(&site.outcome)
            })
            .sum::<u64>()
        + diagnostics
            .rejection_reasons
            .iter()
            .map(|reason| std::mem::size_of_val(reason) as u64 + string_bytes(&reason.code))
            .sum::<u64>()
        + diagnostics
            .warnings
            .iter()
            .map(|warning| {
                std::mem::size_of_val(warning) as u64
                    + string_bytes(&warning.code)
                    + optional_string_bytes(&warning.message)
                    + optional_string_bytes(&warning.site_name)
                    + optional_string_bytes(&warning.rule_group)
                    + warning
                        .rule_ids
                        .iter()
                        .map(|id| string_bytes(id))
                        .sum::<u64>()
            })
            .sum::<u64>()
        + diagnostics
            .site_timings
            .iter()
            .map(|timing| {
                std::mem::size_of_val(timing) as u64
                    + string_bytes(&timing.site_name)
                    + string_bytes(&timing.outcome)
            })
            .sum::<u64>()
}

/// 保守估算一条最近搜索上下文的常驻内存权重。
///
/// 结构体自身尺寸 + 轻量字段长度上界 + 条目/键开销，整体乘以 2 的保守系数，
/// 最低 1024 B；全程不进行 JSON 序列化。
fn last_context_weight(context: &SearchLastContext) -> u64 {
    last_context_weight_parts(&context.params, &context.results, &context.diagnostics)
}

fn last_context_weight_parts(
    params: &serde_json::Value,
    results: &[SearchContext],
    diagnostics: &Option<SearchDiagnostics>,
) -> u64 {
    let struct_bytes = std::mem::size_of::<SearchLastContext>() as u64
        + results.len() as u64 * std::mem::size_of::<SearchContext>() as u64
        + std::mem::size_of::<Vec<SearchContext>>() as u64
        + std::mem::size_of::<serde_json::Value>() as u64
        + std::mem::size_of::<Option<SearchDiagnostics>>() as u64;
    let payload_bytes = json_value_estimate(params)
        .saturating_add(results.iter().map(search_context_estimate).sum::<u64>())
        .saturating_add(diagnostics_estimate(diagnostics));
    let key_overhead = 128u64;
    (struct_bytes + payload_bytes + key_overhead)
        .saturating_mul(2)
        .max(SEARCH_RESULT_MIN_WEIGHT)
}

/// 站点种子缓存中的一条数据（返回给 API 的扁平视图）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentCacheItem {
    /// 种子缓存的唯一摘要键（长度前缀 SHA-256 十六进制小写）。
    pub hash: String,
    /// 站点域名。
    pub domain: String,
    /// 种子标题。
    pub title: Option<String>,
    /// 种子描述（`brief=true` 时最多 200 字符）。
    pub description: Option<String>,
    /// 文件大小（字节）。
    pub size: Option<u64>,
    /// 发布时间文本。
    pub pubdate: Option<String>,
    /// 站点名称。
    pub site_name: Option<String>,
    /// 识别出的媒体名称。
    pub media_name: Option<String>,
    /// 识别出的发行年份。
    pub media_year: Option<String>,
    /// 媒体类型。
    pub media_type: Option<MediaType>,
    /// 媒体数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 季集展示文本。
    pub season_episode: Option<String>,
    /// 资源规格展示文本。
    pub resource_term: Option<String>,
    /// 种子下载链接。
    pub enclosure: Option<String>,
    /// 详情页面地址。
    pub page_url: Option<String>,
    /// 海报地址。
    pub poster_path: Option<String>,
    /// 背景图片地址。
    pub backdrop_path: Option<String>,
}

/// 种子缓存统计与明细。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentCacheData {
    /// 缓存条目总数（未过滤）。
    pub count: usize,
    /// 包含缓存条目的站点（域名）数量。
    pub sites: usize,
    /// 当前筛选条件命中的明细。
    pub data: Vec<TorrentCacheItem>,
    /// 当前筛选条件命中的条目数。
    pub total: usize,
    /// 全部缓存中可筛选的站点名称（去重排序）。
    pub site_names: Vec<String>,
}

/// 种子重新识别后的媒体身份。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentReidentifyData {
    /// 识别出的媒体名称。
    pub media_name: Option<String>,
    /// 识别出的发行年份。
    pub media_year: Option<String>,
    /// 媒体类型。
    pub media_type: Option<MediaType>,
    /// 媒体数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
}

/// 列表与重新识别需要的种子字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CachedTorrent {
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    pubdate: String,
    #[serde(default)]
    site_name: String,
    #[serde(default)]
    enclosure: String,
    #[serde(default)]
    page_url: String,
}

/// 种子缓存内部存储的紧凑条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TorrentCacheEntry {
    torrent: CachedTorrent,
    #[serde(default)]
    media_name: Option<String>,
    #[serde(default)]
    media_year: Option<String>,
    #[serde(default)]
    media_type: Option<MediaType>,
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    media_id: Option<String>,
    #[serde(default)]
    season_episode: Option<String>,
    #[serde(default)]
    resource_term: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
}

struct TorrentCacheSlot {
    payload: Arc<str>,
    weight: u64,
    generation: u64,
    expires_at: Instant,
}

struct TorrentCacheInner {
    entries: HashMap<(String, String), TorrentCacheSlot>,
    order: VecDeque<(String, String, u64)>,
    generation: u64,
    total_weight: u64,
    max_bytes: u64,
    max_entries: usize,
    ttl: Duration,
}

impl TorrentCacheInner {
    fn purge_expired(&mut self, now: Instant) {
        let expired: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|(_, slot)| slot.expires_at <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.remove_entry(&key);
        }
    }

    fn remove_entry(&mut self, key: &(String, String)) -> bool {
        if let Some(slot) = self.entries.remove(key) {
            self.total_weight = self.total_weight.saturating_sub(slot.weight);
            true
        } else {
            false
        }
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn compact_order(&mut self) {
        if self.order.len() <= self.entries.len().saturating_mul(2).saturating_add(64) {
            return;
        }
        let mut live: Vec<(String, String, u64)> = self
            .entries
            .iter()
            .map(|(key, slot)| (key.0.clone(), key.1.clone(), slot.generation))
            .collect();
        live.sort_by_key(|(_, _, generation)| *generation);
        self.order = live.into_iter().collect();
    }

    fn evict_oldest_except(&mut self, keep: Option<&(String, String)>) -> bool {
        while let Some((domain, hash, generation)) = self.order.pop_front() {
            let key = (domain, hash);
            if keep == Some(&key) {
                continue;
            }
            let matches = self
                .entries
                .get(&key)
                .is_some_and(|slot| slot.generation == generation);
            if matches {
                self.remove_entry(&key);
                return true;
            }
        }
        false
    }

    /// 写入/更新一条缓存；`update_only` 为真时条目必须已存在。
    ///
    /// 更新已有 key 时先按“旧条目权重 + 可淘汰的其他最老条目”判断新权重能否
    /// 容纳；不能容纳则拒绝更新并保留旧值，且不淘汰任何无关条目。条目上限
    /// 只在插入新 key 时触发淘汰。
    fn put(
        &mut self,
        key: (String, String),
        payload: Arc<str>,
        weight: u64,
        now: Instant,
        update_only: bool,
        expected_generation: Option<u64>,
    ) -> bool {
        self.purge_expired(now);
        if weight > self.max_bytes {
            return false;
        }
        let existing = self.entries.contains_key(&key);
        if update_only && !existing {
            return false;
        }
        if let Some(expected) = expected_generation {
            if self
                .entries
                .get(&key)
                .is_none_or(|slot| slot.generation != expected)
            {
                return false;
            }
        }
        if existing {
            // 更新已存在 key 绝不淘汰无关条目：新权重超预算时直接拒绝更新并
            // 保留旧值；只有旧值替换后能放进预算才继续。
            let old_weight = self.entries.get(&key).map(|slot| slot.weight).unwrap_or(0);
            if self
                .total_weight
                .saturating_sub(old_weight)
                .saturating_add(weight)
                > self.max_bytes
            {
                return false;
            }
            self.remove_entry(&key);
        } else {
            while self.entries.len() >= self.max_entries {
                if !self.evict_oldest_except(None) {
                    break;
                }
            }
            while self.total_weight.saturating_add(weight) > self.max_bytes {
                if !self.evict_oldest_except(Some(&key)) {
                    break;
                }
            }
            if self.total_weight.saturating_add(weight) > self.max_bytes {
                return false;
            }
        }
        let generation = self.next_generation();
        let expires_at = now + self.ttl;
        self.total_weight = self.total_weight.saturating_add(weight);
        self.entries.insert(
            key.clone(),
            TorrentCacheSlot {
                payload,
                weight,
                generation,
                expires_at,
            },
        );
        self.order.push_back((key.0, key.1, generation));
        self.compact_order();
        true
    }
}

/// 站点种子缓存。
///
/// 键为 `(domain, sha256_len_prefix_hex(title, description, enclosure))`；
/// 总量 4 MiB（按紧凑 JSON 载荷字节 + 固定常驻开销计重）、硬条目上限 2000、
/// TTL 1 小时。锁内只完成过期清理、条目/字节淘汰与插入，JSON 编解码在锁外完成；
/// 并发下条目不超过 2000、字节权重不超过 4 MiB。哈希始终基于完整原始描述，
/// `list(brief=true)` 只截断返回值。
#[derive(Clone)]
pub struct TorrentCache {
    inner: Arc<Mutex<TorrentCacheInner>>,
}

impl TorrentCache {
    /// 使用默认上限（4 MiB / 2000 条 / TTL 1 小时）创建缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(
            TORRENT_CACHE_MAX_BYTES,
            TORRENT_CACHE_MAX_ENTRIES,
            TORRENT_CACHE_TTL,
        )
    }

    fn with_config(max_bytes: u64, max_entries: u64, ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TorrentCacheInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
                generation: 0,
                total_weight: 0,
                max_bytes,
                max_entries: usize::try_from(max_entries).unwrap_or(usize::MAX),
                ttl,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TorrentCacheInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 写入一条搜索结果对应的种子。
    ///
    /// 返回缓存哈希键；没有 `torrent_info` 或条目超过总容量时返回 `None`。
    pub fn insert(&self, context: &SearchContext) -> Option<String> {
        let torrent = context.torrent_info.as_ref()?;
        let domain = torrent_domain(torrent);
        self.insert_for_site(&domain, context)
    }

    /// 按站点 `domain` 写入一条种子缓存。
    ///
    /// 引擎传入 [`omni_storage::SiteRecord::domain`] 以保证多站点同主机场景下
    /// 缓存键仍按站点隔离；`domain` 为空时回退到页面链接主机。
    pub fn insert_for_site(&self, domain: &str, context: &SearchContext) -> Option<String> {
        let torrent = context.torrent_info.as_ref()?;
        let domain = domain.trim();
        let domain = if domain.is_empty() {
            torrent_domain(torrent)
        } else {
            omni_storage::normalize_domain(domain)
        };
        let hash = torrent_hash(torrent);
        let entry = entry_from_context(context, torrent);
        let payload = serde_json::to_string(&entry).ok()?;
        let weight = torrent_cache_weight(payload.len());
        let mut inner = self.lock();
        let stored = inner.put(
            (domain, hash.clone()),
            Arc::from(payload.as_str()),
            weight,
            Instant::now(),
            false,
            None,
        );
        stored.then_some(hash)
    }

    /// 按缓存哈希精确取回单条种子（不截断描述）；不存在或已过期返回 `None`。
    #[must_use]
    pub fn get_by_hash(&self, hash: &str) -> Option<TorrentCacheItem> {
        let hash = hash.trim();
        if hash.is_empty() {
            return None;
        }
        let now = Instant::now();
        let snapshot: Option<((String, String), Arc<str>)> = {
            let mut inner = self.lock();
            inner.purge_expired(now);
            inner
                .entries
                .iter()
                .find(|((_, key_hash), _)| key_hash == hash)
                .map(|(key, slot)| (key.clone(), Arc::clone(&slot.payload)))
        };
        let ((domain, key_hash), payload) = snapshot?;
        let entry: TorrentCacheEntry = serde_json::from_str(&payload).ok()?;
        Some(item_from_entry(&domain, &key_hash, &entry, false))
    }

    /// 查询种子缓存。
    ///
    /// - `title`：标题不区分大小写包含匹配；
    /// - `site`：站点名称精确匹配；
    /// - `brief`：描述最多返回 200 字符（不影响缓存键与后续查询）。
    #[must_use]
    pub fn list(&self, title: Option<&str>, site: Option<&str>, brief: bool) -> TorrentCacheData {
        let title_filter = title
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase);
        let site_filter = site.map(str::trim).filter(|value| !value.is_empty());
        let snapshots: Vec<((String, String), Arc<str>)> = {
            let now = Instant::now();
            let mut inner = self.lock();
            inner.purge_expired(now);
            inner
                .entries
                .iter()
                .map(|(key, slot)| (key.clone(), Arc::clone(&slot.payload)))
                .collect()
        };
        let mut entries: Vec<((String, String), TorrentCacheEntry)> = snapshots
            .into_iter()
            .filter_map(|(key, payload)| {
                serde_json::from_str::<TorrentCacheEntry>(&payload)
                    .ok()
                    .map(|entry| (key, entry))
            })
            .collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));

        let count = entries.len();
        let mut domains: BTreeSet<String> = BTreeSet::new();
        let mut site_names: BTreeSet<String> = BTreeSet::new();
        let mut data: Vec<TorrentCacheItem> = Vec::new();
        let mut total = 0usize;
        for ((domain, hash), entry) in entries {
            domains.insert(domain.clone());
            let site_name = entry.torrent.site_name.clone();
            if !site_name.is_empty() {
                site_names.insert(site_name.clone());
            }
            if let Some(filter) = title_filter.as_deref() {
                if !entry.torrent.title.to_lowercase().contains(filter) {
                    continue;
                }
            }
            if let Some(filter) = site_filter {
                if site_name != filter {
                    continue;
                }
            }
            total += 1;
            data.push(item_from_entry(&domain, &hash, &entry, brief));
        }

        TorrentCacheData {
            count,
            sites: domains.len(),
            data,
            total,
            site_names: site_names.into_iter().collect(),
        }
    }

    /// 删除指定域名与哈希的条目，返回是否删除成功。
    pub fn delete(&self, domain: &str, hash: &str) -> bool {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner.remove_entry(&(domain.to_owned(), hash.to_owned()))
    }

    /// 清空全部条目。
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.order.clear();
        inner.total_weight = 0;
    }

    /// 当前条目数（清理过期条目后统计）。
    #[must_use]
    pub fn len(&self) -> u64 {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner.entries.len() as u64
    }

    /// 当前是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 当前加权字节数（清理过期条目后统计）。
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        let now = Instant::now();
        let mut inner = self.lock();
        inner.purge_expired(now);
        inner.total_weight
    }

    /// 重新识别后更新条目身份。
    ///
    /// `media_source` 与 `media_id` 均非空视为已识别：写入媒体身份字段；
    /// 否则清空身份字段。`media_info` 为 `Some` 时完整覆盖媒体字段（含
    /// `poster_path` / `backdrop_path`，即使为 `None` 也清空）；为 `None` 时
    /// 清空海报/背景图。新条目权重超过预算时拒绝更新并保留旧值。返回更新后
    /// 的身份摘要；条目不存在或未写入时返回 `None`。
    pub fn update_identity(
        &self,
        domain: &str,
        hash: &str,
        media_source: &str,
        media_id: &str,
        media_info: Option<MediaInfo>,
        meta_info: Option<MetaInfo>,
    ) -> Option<TorrentReidentifyData> {
        let key = (domain.to_owned(), hash.to_owned());
        let source = media_source.trim();
        let id = media_id.trim();
        let recognized = !source.is_empty() && !id.is_empty();
        // 快照 → 锁外反序列化/修改/序列化 → 带 generation 的 CAS 写回。
        // 最多尝试 3 次；删除/清空/过期导致 key 消失时立即返回 None，绝不复活。
        for _ in 0..3 {
            let (payload, expected_generation) = {
                let now = Instant::now();
                let mut inner = self.lock();
                inner.purge_expired(now);
                let slot = inner.entries.get(&key)?;
                (Arc::clone(&slot.payload), slot.generation)
            };
            let mut entry: TorrentCacheEntry = serde_json::from_str(&payload).ok()?;
            if let Some(meta) = meta_info.as_ref() {
                if let Some(name) = non_empty(&Some(meta.name.clone()))
                    .or_else(|| non_empty(&Some(meta.cn_name.clone())))
                    .or_else(|| non_empty(&Some(meta.en_name.clone())))
                {
                    entry.media_name = Some(name);
                }
                if let Some(year) = non_empty(&Some(meta.year.clone())) {
                    entry.media_year = Some(year);
                }
                if meta.media_type != MediaType::Unknown {
                    entry.media_type = Some(meta.media_type);
                }
                if let Some(season_episode) = non_empty(&Some(meta.season_episode.clone())) {
                    entry.season_episode = Some(season_episode);
                }
                let resource_term = non_empty(&Some(meta.resource_type.clone()));
                if resource_term.is_some() {
                    entry.resource_term = resource_term;
                }
            }
            match media_info.as_ref() {
                Some(info) => {
                    if let Some(name) = non_empty(&Some(info.title.clone())) {
                        entry.media_name = Some(name);
                    }
                    if let Some(year) = non_empty(&info.year) {
                        entry.media_year = Some(year);
                    }
                    if info.media_type != MediaType::Unknown {
                        entry.media_type = Some(info.media_type);
                    }
                    entry.poster_path = info.poster_path.clone();
                    entry.backdrop_path = info.backdrop_path.clone();
                }
                None => {
                    entry.poster_path = None;
                    entry.backdrop_path = None;
                }
            }
            if recognized {
                entry.media_source = Some(source.to_owned());
                entry.media_id = Some(id.to_owned());
            } else {
                entry.media_source = None;
                entry.media_id = None;
            }
            let data = reidentify_data(&entry);
            let payload = serde_json::to_string(&entry).ok()?;
            let weight = torrent_cache_weight(payload.len());
            let now = Instant::now();
            let mut inner = self.lock();
            inner.purge_expired(now);
            if inner.put(
                key.clone(),
                Arc::from(payload.as_str()),
                weight,
                now,
                true,
                Some(expected_generation),
            ) {
                return Some(data);
            }
            // CAS 失败：key 已消失说明被删除/清空/过期，绝不重试复活；
            // 仍存在且 generation 已变化说明被并发覆盖，继续有限重试。
            let retry = inner
                .entries
                .get(&key)
                .is_some_and(|slot| slot.generation != expected_generation);
            drop(inner);
            if !retry {
                return None;
            }
        }
        None
    }

    /// 读取条目的标题与描述（引擎重新识别时使用）。
    pub(crate) fn get_title_description(
        &self,
        domain: &str,
        hash: &str,
    ) -> Option<(String, String)> {
        let key = (domain.to_owned(), hash.to_owned());
        let payload = {
            let now = Instant::now();
            let mut inner = self.lock();
            inner.purge_expired(now);
            inner
                .entries
                .get(&key)
                .map(|slot| Arc::clone(&slot.payload))?
        };
        let entry: TorrentCacheEntry = serde_json::from_str(&payload).ok()?;
        Some((entry.torrent.title, entry.torrent.description))
    }
}

impl Default for TorrentCache {
    fn default() -> Self {
        Self::new()
    }
}

/// 从媒体信息的原生 ID 字段推导数据源内 ID。
fn media_info_native_id(info: &MediaInfo) -> Option<String> {
    info.tmdb_id.map(|id| id.to_string()).or_else(|| {
        info.douban_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// 由搜索上下文构造紧凑种子缓存条目。
fn entry_from_context(context: &SearchContext, torrent: &TorrentInfo) -> TorrentCacheEntry {
    let media = context.media_info.as_deref();
    let meta = context.meta_info.as_deref();
    let media_name = non_empty(&media.map(|info| info.title.clone()))
        .or_else(|| non_empty(&meta.map(|meta| meta.name.clone())));
    let media_year = non_empty(&media.and_then(|info| info.year.clone()))
        .or_else(|| non_empty(&meta.map(|meta| meta.year.clone())));
    let media_type = media
        .map(|info| info.media_type)
        .filter(|kind| *kind != MediaType::Unknown)
        .or_else(|| {
            meta.map(|meta| meta.media_type)
                .filter(|kind| *kind != MediaType::Unknown)
        });
    let media_source = non_empty(&media.map(|info| info.source.clone()))
        .or_else(|| non_empty(&meta.and_then(|meta| meta.media_source.clone())))
        .or_else(|| non_empty(&torrent.media_source));
    let media_id = media
        .and_then(media_info_native_id)
        .or_else(|| non_empty(&meta.and_then(|meta| meta.media_id.clone())))
        .or_else(|| non_empty(&torrent.media_id));
    let season_episode = non_empty(&meta.map(|meta| meta.season_episode.clone()));
    let resource_term = non_empty(&meta.map(|meta| meta.resource_type.clone()));
    TorrentCacheEntry {
        torrent: CachedTorrent {
            title: torrent.title.clone().unwrap_or_default(),
            description: torrent.description.clone().unwrap_or_default(),
            size: torrent.size,
            pubdate: torrent.pubdate.clone().unwrap_or_default(),
            site_name: torrent.site_name.clone().unwrap_or_default(),
            enclosure: torrent.enclosure.clone().unwrap_or_default(),
            page_url: torrent.page_url.clone().unwrap_or_default(),
        },
        media_name,
        media_year,
        media_type,
        media_source,
        media_id,
        season_episode,
        resource_term,
        poster_path: media.and_then(|info| info.poster_path.clone()),
        backdrop_path: media.and_then(|info| info.backdrop_path.clone()),
    }
}

/// 种子缓存哈希：`SHA-256(len(title):title | len(description):description | len(enclosure):enclosure)` 的小写十六进制。
///
/// 每个字段以 UTF-8 字节长度十进制 + `:` 前缀，字段间用 `|` 分隔，长度前缀
/// 消除了字符串拼接歧义（例如 `("ab", "c", "d")` 与 `("a", "bc", "d")` 不碰撞）。
/// 缺省字段按空串处理。
pub(crate) fn torrent_hash(torrent: &TorrentInfo) -> String {
    let mut hasher = Sha256::new();
    for (index, value) in [
        torrent.title.as_deref().unwrap_or(""),
        torrent.description.as_deref().unwrap_or(""),
        torrent.enclosure.as_deref().unwrap_or(""),
    ]
    .iter()
    .enumerate()
    {
        if index > 0 {
            hasher.update(b"|");
        }
        hasher.update(value.len().to_string().as_bytes());
        hasher.update(b":");
        hasher.update(value.as_bytes());
    }
    hex_encode(&hasher.finalize())
}

fn non_empty(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn item_from_entry(
    domain: &str,
    hash: &str,
    entry: &TorrentCacheEntry,
    brief: bool,
) -> TorrentCacheItem {
    let torrent = &entry.torrent;
    let description = Some(torrent.description.clone()).map(|text| {
        if brief {
            text.chars().take(TORRENT_CACHE_BRIEF_CHARS).collect()
        } else {
            text
        }
    });
    TorrentCacheItem {
        hash: hash.to_owned(),
        domain: domain.to_owned(),
        title: Some(torrent.title.clone()),
        description,
        size: (torrent.size > 0).then_some(torrent.size),
        pubdate: non_empty(&Some(torrent.pubdate.clone())),
        site_name: non_empty(&Some(torrent.site_name.clone())),
        media_name: entry.media_name.clone(),
        media_year: entry.media_year.clone(),
        media_type: entry.media_type,
        media_source: entry.media_source.clone(),
        media_id: entry.media_id.clone(),
        season_episode: entry.season_episode.clone(),
        resource_term: entry.resource_term.clone(),
        enclosure: non_empty(&Some(torrent.enclosure.clone())),
        page_url: non_empty(&Some(torrent.page_url.clone())),
        poster_path: entry.poster_path.clone(),
        backdrop_path: entry.backdrop_path.clone(),
    }
}

fn reidentify_data(entry: &TorrentCacheEntry) -> TorrentReidentifyData {
    TorrentReidentifyData {
        media_name: entry.media_name.clone(),
        media_year: entry.media_year.clone(),
        media_type: entry.media_type,
        media_source: entry.media_source.clone(),
        media_id: entry.media_id.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::types::{ScoreBreakdown, SearchContext, TorrentInfo};
    use omni_meta::CustomWordRules;

    fn context_with(title: &str, description: &str, enclosure: &str, size: u64) -> SearchContext {
        SearchContext {
            meta_info: Some(Box::new(omni_meta::recognize_title(
                title,
                description,
                &CustomWordRules::empty(),
            ))),
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                description: Some(description.to_owned()),
                enclosure: Some(enclosure.to_owned()),
                page_url: Some("https://site-a.example/details.php?id=7".to_owned()),
                site_name: Some("SiteA".to_owned()),
                size,
                seeders: 5,
                site_priority: 1,
                ..TorrentInfo::default()
            })),
            score_breakdown: Some(Box::new(ScoreBreakdown {
                total: 42,
                ..ScoreBreakdown::default()
            })),
            ..SearchContext::default()
        }
    }

    fn raw_context(title: &str, description: &str, enclosure: &str) -> SearchContext {
        SearchContext {
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                description: Some(description.to_owned()),
                enclosure: Some(enclosure.to_owned()),
                page_url: Some("https://site-a.example/details.php?id=7".to_owned()),
                site_name: Some("SiteA".to_owned()),
                size: 100,
                ..TorrentInfo::default()
            })),
            ..SearchContext::default()
        }
    }

    fn sha256_hex(text: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        hex_encode(&hasher.finalize())
    }

    #[test]
    fn last_context_empty_shape() {
        let empty = SearchLastContext::empty();
        assert_eq!(empty.params, serde_json::json!({}));
        assert!(empty.results.is_empty());
        assert!(empty.diagnostics.is_none());
    }

    #[test]
    fn result_cache_stores_gets_and_removes() {
        let cache = SearchResultCache::new();
        assert!(cache.get(7).is_none());
        let context = SearchLastContext {
            params: serde_json::json!({"keyword": "show"}),
            results: vec![context_with(
                "Show 2024 1080p",
                "desc",
                "https://s.example/1",
                10,
            )],
            diagnostics: Some(SearchDiagnostics::default()),
        };
        cache.store(7, context.clone());
        let loaded = cache.get(7).expect("stored context");
        assert_eq!(loaded.params, context.params);
        assert_eq!(loaded.results.len(), 1);
        assert_eq!(cache.len(), 1);
        assert!(cache.weighted_size() >= SEARCH_RESULT_MIN_WEIGHT);
        assert!(cache.remove(7));
        assert!(cache.get(7).is_none());
        assert!(!cache.remove(7));
    }

    #[test]
    fn result_cache_skips_oversized_entries_and_clears_old() {
        let cache = SearchResultCache::new();
        cache.store(1, SearchLastContext::empty());
        assert!(cache.get(1).is_some());
        let context = SearchLastContext {
            params: serde_json::json!({"blob": "x".repeat(300 * 1024)}),
            ..SearchLastContext::default()
        };
        cache.store(1, context);
        assert!(
            cache.get(1).is_none(),
            "oversized store must clear old entry"
        );
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.weighted_size(), 0);
    }

    #[test]
    fn result_cache_respects_byte_capacity() {
        let cache = SearchResultCache::new();
        for user in 0..80 {
            let context = SearchLastContext {
                params: serde_json::json!({"blob": "y".repeat(100 * 1024)}),
                ..SearchLastContext::default()
            };
            cache.store(user, context);
        }
        assert!(cache.weighted_size() <= SEARCH_RESULT_CACHE_MAX_BYTES);
        assert!(cache.len() < 80);
        assert!(!cache.is_empty());
    }

    #[test]
    fn result_cache_ttl_expires_entries() {
        let cache =
            SearchResultCache::with_config(4 * 1024 * 1024, 256 * 1024, Duration::from_millis(40));
        cache.store(1, SearchLastContext::empty());
        assert!(cache.get(1).is_some());
        std::thread::sleep(Duration::from_millis(90));
        assert!(cache.get(1).is_none());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.weighted_size(), 0);
    }

    #[test]
    fn result_cache_ten_thousand_writes_stay_bounded() {
        let cache = SearchResultCache::new();
        for index in 0..10_000u64 {
            let context = SearchLastContext {
                params: serde_json::json!({"keyword": format!("show-{index}")}),
                ..SearchLastContext::default()
            };
            cache.store((index % 100) as i64, context);
        }
        assert!(cache.len() <= SEARCH_RESULT_CACHE_MAX_ENTRIES as u64);
        assert!(cache.weighted_size() <= SEARCH_RESULT_CACHE_MAX_BYTES);
        assert!(cache.weighted_size() > 0);
    }

    #[test]
    fn result_cache_updating_existing_key_does_not_evict_others() {
        let cache = SearchResultCache::new();
        for user in 0..SEARCH_RESULT_CACHE_MAX_ENTRIES as i64 {
            cache.store(
                user,
                SearchLastContext {
                    params: serde_json::json!({"keyword": format!("k-{user}")}),
                    ..SearchLastContext::default()
                },
            );
        }
        assert_eq!(cache.len(), SEARCH_RESULT_CACHE_MAX_ENTRIES as u64);
        cache.store(
            0,
            SearchLastContext {
                params: serde_json::json!({"keyword": "updated"}),
                ..SearchLastContext::default()
            },
        );
        assert_eq!(cache.len(), SEARCH_RESULT_CACHE_MAX_ENTRIES as u64);
        for user in 0..SEARCH_RESULT_CACHE_MAX_ENTRIES as i64 {
            assert!(
                cache.get(user).is_some(),
                "user {user} should remain cached"
            );
        }
        assert_eq!(
            cache
                .get(0)
                .and_then(|ctx| ctx.params["keyword"].as_str().map(str::to_owned)),
            Some("updated".to_owned())
        );
    }

    #[test]
    fn torrent_cache_hash_is_length_prefixed_sha256_and_collision_free() {
        let first = TorrentInfo {
            title: Some("ab".to_owned()),
            description: Some("c".to_owned()),
            enclosure: Some("d".to_owned()),
            ..TorrentInfo::default()
        };
        let second = TorrentInfo {
            title: Some("a".to_owned()),
            description: Some("bc".to_owned()),
            enclosure: Some("d".to_owned()),
            ..TorrentInfo::default()
        };
        let first_hash = torrent_hash(&first);
        let second_hash = torrent_hash(&second);
        assert_eq!(first_hash.len(), 64);
        assert_eq!(second_hash.len(), 64);
        assert_ne!(
            first_hash, second_hash,
            "length prefixes must prevent concatenation collisions"
        );
        let expected = sha256_hex("2:ab|1:c|1:d");
        assert_eq!(first_hash, expected);
        let mut different_enclosure = first.clone();
        different_enclosure.enclosure = Some("e".to_owned());
        assert_ne!(first_hash, torrent_hash(&different_enclosure));
    }

    #[test]
    fn torrent_cache_insert_hashes_full_description_and_brief_only_truncates() {
        let cache = TorrentCache::new();
        let long_description = "d".repeat(600);
        let context = context_with(
            "Show 2024 1080p",
            &long_description,
            "https://s.example/download?id=1",
            2048,
        );
        let hash = cache.insert(&context).expect("hash returned");
        let expected = sha256_hex(&format!(
            "{}:{}|{}:{}|{}:{}",
            "Show 2024 1080p".len(),
            "Show 2024 1080p",
            long_description.len(),
            long_description,
            "https://s.example/download?id=1".len(),
            "https://s.example/download?id=1"
        ));
        assert_eq!(hash, expected);
        assert_eq!(hash.len(), 64);
        assert_eq!(cache.len(), 1);

        let brief = cache.list(None, None, true);
        assert_eq!(brief.count, 1);
        assert_eq!(brief.total, 1);
        assert_eq!(brief.sites, 1);
        assert_eq!(brief.site_names, vec!["SiteA".to_owned()]);
        let item = &brief.data[0];
        assert_eq!(
            item.description.as_deref().map(|d| d.chars().count()),
            Some(200)
        );
        assert_eq!(item.hash, expected);
        assert_eq!(item.media_name.as_deref(), Some("Show"));

        let full = cache.list(None, None, false);
        assert_eq!(
            full.data[0].description.as_deref(),
            Some(long_description.as_str())
        );
        assert_eq!(full.data[0].hash, expected);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn torrent_cache_list_filters_and_deletes_and_clears() {
        let cache = TorrentCache::new();
        let first = context_with("Alpha Show 1080p", "desc", "https://s.example/1", 100);
        let second = context_with("Beta Show 720p", "desc", "https://s.example/2", 200);
        let hash = cache.insert(&first).expect("first hash");
        cache.insert(&second).expect("second hash");
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.list(Some("alpha"), None, false).total, 1);
        assert_eq!(cache.list(Some("SHOW"), None, false).total, 2);
        assert_eq!(cache.list(None, Some("SiteA"), false).total, 2);
        assert_eq!(cache.list(None, Some("sitea"), false).total, 0);
        assert_eq!(cache.list(Some("missing"), None, false).total, 0);
        assert_eq!(cache.list(None, None, false).count, 2);

        assert!(cache.delete("site-a.example", &hash));
        assert!(!cache.delete("site-a.example", &hash));
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
        assert_eq!(cache.weighted_size(), 0);
    }

    #[test]
    fn torrent_cache_insert_for_site_and_title_description() {
        let cache = TorrentCache::new();
        let context = context_with("Show 2024 1080p", "desc", "https://s.example/1", 100);
        let hash = cache
            .insert_for_site("Site-B.Example", &context)
            .expect("hash");
        assert_eq!(cache.len(), 1);
        let listed = cache.list(None, None, false);
        assert_eq!(listed.data[0].domain, "site-b.example");
        assert_eq!(
            cache.get_title_description("site-b.example", &hash),
            Some(("Show 2024 1080p".to_owned(), "desc".to_owned()))
        );
        assert!(
            cache
                .get_title_description("missing.example", &hash)
                .is_none()
        );
    }

    #[test]
    fn torrent_cache_reidentifies_identity_and_clears_media_assets() {
        let cache = TorrentCache::new();
        let mut context = context_with("Show 2024 1080p", "desc", "https://s.example/1", 100);
        context.media_info = Some(Arc::new(MediaInfo {
            title: "Old Show".to_owned(),
            year: Some("2024".to_owned()),
            media_type: MediaType::Tv,
            poster_path: Some("/old-poster.jpg".to_owned()),
            backdrop_path: Some("/old-backdrop.jpg".to_owned()),
            ..MediaInfo::default()
        }));
        let hash = cache.insert(&context).expect("hash");
        let domain = "site-a.example";
        let listed = cache.list(None, None, false);
        assert_eq!(
            listed.data[0].poster_path.as_deref(),
            Some("/old-poster.jpg")
        );
        assert_eq!(
            listed.data[0].backdrop_path.as_deref(),
            Some("/old-backdrop.jpg")
        );

        let media = MediaInfo {
            title: "Show".to_owned(),
            year: Some("2024".to_owned()),
            media_type: MediaType::Tv,
            poster_path: None,
            backdrop_path: None,
            ..MediaInfo::default()
        };
        let mut meta =
            omni_meta::recognize_title("Show 2024 1080p", "desc", &CustomWordRules::empty());
        meta.media_source = Some("tmdb".to_owned());
        meta.media_id = Some("123".to_owned());

        let data = cache
            .update_identity(domain, &hash, "tmdb", "123", Some(media), Some(meta))
            .expect("entry exists");
        assert_eq!(data.media_source.as_deref(), Some("tmdb"));
        assert_eq!(data.media_id.as_deref(), Some("123"));
        assert_eq!(data.media_name.as_deref(), Some("Show"));
        assert_eq!(data.media_year.as_deref(), Some("2024"));
        assert_eq!(data.media_type, Some(MediaType::Tv));

        let listed = cache.list(None, None, false);
        assert_eq!(listed.data[0].media_source.as_deref(), Some("tmdb"));
        assert_eq!(listed.data[0].media_id.as_deref(), Some("123"));
        assert_eq!(listed.data[0].media_type, Some(MediaType::Tv));
        assert_eq!(listed.data[0].poster_path, None, "poster must be cleared");
        assert_eq!(
            listed.data[0].backdrop_path, None,
            "backdrop must be cleared"
        );

        // 空身份写回时清空媒体来源/ID，但保留已识别的媒体类型。
        let cleared = cache
            .update_identity(domain, &hash, "", "", None, None)
            .expect("entry exists");
        assert!(cleared.media_source.is_none());
        assert!(cleared.media_id.is_none());
        assert_eq!(cleared.media_type, Some(MediaType::Tv));
        let listed = cache.list(None, None, false);
        assert!(listed.data[0].media_source.is_none());
        assert!(
            cache
                .update_identity("other.example", &hash, "tmdb", "1", None, None)
                .is_none()
        );
    }

    #[test]
    fn torrent_cache_enforces_hard_entry_cap() {
        let cache = TorrentCache::new();
        for index in 0..2005 {
            let context = context_with(
                &format!("Show {index} 1080p"),
                "desc",
                &format!("https://s.example/{index}"),
                100,
            );
            cache.insert(&context).expect("hash");
        }
        assert_eq!(cache.len(), TORRENT_CACHE_MAX_ENTRIES);
        assert!(cache.weighted_size() <= TORRENT_CACHE_MAX_BYTES);
    }

    #[test]
    fn torrent_cache_respects_byte_capacity() {
        let cache = TorrentCache::new();
        let big = "z".repeat(200 * 1024);
        for index in 0..30 {
            let context = context_with(
                &format!("Big {index} 1080p"),
                &big,
                &format!("https://s.example/{index}"),
                100,
            );
            cache.insert(&context);
        }
        assert!(cache.weighted_size() <= TORRENT_CACHE_MAX_BYTES);
        assert!(cache.len() < 30);
    }

    #[test]
    fn torrent_cache_ttl_expires_entries() {
        let cache = TorrentCache::with_config(4 * 1024 * 1024, 2000, Duration::from_millis(40));
        cache.insert(&context_with("Show", "desc", "https://s.example/1", 1));
        assert_eq!(cache.len(), 1);
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(cache.len(), 0);
        assert!(cache.list(None, None, false).data.is_empty());
        assert_eq!(cache.weighted_size(), 0);
    }

    #[test]
    fn torrent_cache_concurrent_inserts_stay_bounded() {
        let cache = TorrentCache::new();
        let mut handles = Vec::new();
        for thread in 0..16u64 {
            let cache = cache.clone();
            handles.push(std::thread::spawn(move || {
                for index in 0..500u64 {
                    let title = format!("Concurrent {thread}-{index} 1080p");
                    let context = raw_context(
                        &title,
                        "desc",
                        &format!("https://s.example/{thread}/{index}"),
                    );
                    let _ = cache.insert(&context);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("thread joins");
        }
        assert!(cache.len() <= TORRENT_CACHE_MAX_ENTRIES);
        assert!(cache.weighted_size() <= TORRENT_CACHE_MAX_BYTES);
        assert_eq!(cache.len(), TORRENT_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn torrent_cache_update_existing_key_does_not_evict_unrelated() {
        let cache = TorrentCache::new();
        let mut hashes = Vec::new();
        for index in 0..2000u64 {
            let context = context_with(
                &format!("Update {index} 1080p"),
                "desc",
                &format!("https://s.example/{index}"),
                100,
            );
            hashes.push(cache.insert(&context).expect("hash"));
        }
        assert_eq!(cache.len(), 2000);
        let keep_index = 1500usize;
        let keep = &cache.list(None, None, false).data;
        let keep_hash = hashes[keep_index].clone();
        let keep_title = cache
            .get_title_description("site-a.example", &keep_hash)
            .map(|(title, _)| title)
            .expect("kept entry");
        assert!(keep.iter().any(|item| item.hash == keep_hash));

        // 同一 title+description+enclosure 仍映射同一 hash；只改 page_url 让 payload 变化。
        let mut updated = context_with("Update 0 1080p", "desc", "https://s.example/0", 100);
        if let Some(info) = updated.torrent_info.as_mut() {
            info.page_url = Some("https://site-a.example/details.php?id=7&updated=1".to_owned());
        }
        let updated_hash = cache.insert(&updated).expect("hash");
        assert_eq!(updated_hash, hashes[0]);
        assert_eq!(
            cache.len(),
            2000,
            "updating an existing key must not evict others"
        );
        assert_eq!(
            cache
                .get_title_description("site-a.example", &keep_hash)
                .map(|(title, _)| title),
            Some(keep_title)
        );
        assert_eq!(
            cache
                .get_title_description("site-a.example", &updated_hash)
                .map(|(title, _)| title),
            Some("Update 0 1080p".to_owned())
        );
    }

    #[test]
    fn torrent_cache_rejects_oversize_update_and_keeps_old() {
        let cache = TorrentCache::with_config(2048, 2000, TORRENT_CACHE_TTL);
        let context = context_with("Small 2024 1080p", "desc", "https://s.example/1", 100);
        let hash = cache.insert(&context).expect("small entry fits");
        assert_eq!(cache.len(), 1);
        // 紧凑缓存条目只保存展示字段，不含 overview；用超长 title 撑大 payload。
        let huge = MediaInfo {
            title: "H".repeat(4096),
            overview: Some("o".repeat(4096)),
            poster_path: Some("/p.jpg".to_owned()),
            ..MediaInfo::default()
        };
        let updated = cache.update_identity("site-a.example", &hash, "tmdb", "1", Some(huge), None);
        assert!(updated.is_none(), "oversize update must be rejected");
        let listed = cache.list(None, None, false);
        assert_eq!(listed.data.len(), 1);
        assert!(listed.data[0].media_source.is_none(), "old value retained");
        assert_eq!(
            cache
                .get_title_description("site-a.example", &hash)
                .map(|(title, _)| title),
            Some("Small 2024 1080p".to_owned())
        );
    }

    #[test]
    fn result_cache_weight_includes_episode_type_and_trace() {
        let base_context =
            context_with("Weight Show 2024 1080p", "desc", "https://s.example/1", 100);
        let weight_of = |context: SearchContext| {
            last_context_weight(&SearchLastContext {
                results: vec![context],
                ..SearchLastContext::default()
            })
        };
        let base_weight = weight_of(base_context.clone());

        let mut episode_context = base_context.clone();
        let mut media = MediaInfo {
            title: "Weight Show".to_owned(),
            ..MediaInfo::default()
        };
        media.seasons = vec![omni_clients::SeasonInfo {
            episodes: vec![omni_clients::EpisodeInfo {
                episode_type: Some("finale-".repeat(200)),
                ..omni_clients::EpisodeInfo::default()
            }],
            ..omni_clients::SeasonInfo::default()
        }];
        episode_context.media_info = Some(std::sync::Arc::new(media));
        assert!(
            weight_of(episode_context) > base_weight,
            "episode_type bytes must contribute to the cache weight estimate"
        );

        let mut trace_context = base_context.clone();
        let mut meta = (**trace_context.meta_info.as_ref().expect("meta")).clone();
        meta.trace = Some(omni_meta::RecognitionTrace {
            entries: vec![omni_meta::TraceEntry {
                rule: "rule-".repeat(100),
                token: "token-".repeat(100),
                field: "field-".repeat(100),
                confidence: 1.0,
            }],
        });
        trace_context.meta_info = Some(Box::new(meta));
        assert!(
            weight_of(trace_context) > base_weight,
            "trace bytes must contribute to the cache weight estimate"
        );
    }

    #[test]
    fn torrent_cache_update_identity_does_not_resurrect_after_delete() {
        let cache = TorrentCache::new();
        let description = "d".repeat(256 * 1024);
        for attempt in 0..8u64 {
            let context = context_with(
                "Concurrent Show 2024 1080p",
                &description,
                &format!("https://site-a.example/dl/{attempt}.torrent"),
                1024,
            );
            let hash = cache
                .insert_for_site("site-a.example", &context)
                .expect("insert succeeds");
            let updater_hash = hash.clone();
            let deleted = std::thread::scope(|scope| {
                let updater = scope.spawn(|| {
                    cache.update_identity(
                        "site-a.example",
                        &updater_hash,
                        "tmdb",
                        "550",
                        None,
                        None,
                    )
                });
                std::thread::sleep(Duration::from_micros(200));
                let deleted = cache.delete("site-a.example", &updater_hash);
                let updated = updater.join().expect("updater thread joins");
                (deleted, updated)
            });
            let _ = deleted;
            assert_eq!(
                cache.len(),
                0,
                "delete must not be undone by concurrent update_identity"
            );
        }
    }

    #[test]
    fn torrent_cache_update_identity_does_not_resurrect_after_clear() {
        let cache = TorrentCache::new();
        let description = "c".repeat(256 * 1024);
        for attempt in 0..8u64 {
            let context = context_with(
                "Concurrent Show 2024 1080p",
                &description,
                &format!("https://site-a.example/dl/clear-{attempt}.torrent"),
                1024,
            );
            let hash = cache
                .insert_for_site("site-a.example", &context)
                .expect("insert succeeds");
            let updater_hash = hash.clone();
            let updated = std::thread::scope(|scope| {
                let updater = scope.spawn(|| {
                    cache.update_identity(
                        "site-a.example",
                        &updater_hash,
                        "tmdb",
                        "551",
                        None,
                        None,
                    )
                });
                std::thread::sleep(Duration::from_micros(200));
                cache.clear();
                updater.join().expect("updater thread joins")
            });
            let _ = updated;
            assert_eq!(
                cache.len(),
                0,
                "clear must not be undone by concurrent update_identity"
            );
        }
    }
}
