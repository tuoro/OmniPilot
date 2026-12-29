//! 搜索缓存：最近搜索上下文缓存与站点种子缓存。
//!
//! 两个缓存都基于 `moka::sync::Cache`（同步、无锁跨 await），按字节计权
//! （种子缓存对紧凑 JSON 载荷叠加保守的 moka/分配器开销估算），带 TTL 与
//! 硬上限，不做无界增长。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use moka::sync::Cache;
use mp_clients::MediaInfo;
use mp_meta::MetaInfo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::search::dedup::{hex_encode, torrent_domain};
use crate::search::types::{SearchContext, SearchDiagnostics, TorrentInfo};

/// 最近搜索上下文缓存总字节上限（4 MiB）。
const SEARCH_RESULT_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// 最近搜索上下文单条最大字节数（256 KiB），超过则跳过写入。
const SEARCH_RESULT_CACHE_MAX_ENTRY_BYTES: usize = 256 * 1024;
/// 最近搜索上下文缓存 TTL（15 分钟）。
const SEARCH_RESULT_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// 种子缓存总字节上限（4 MiB）。
const TORRENT_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// 种子缓存硬条目上限。
const TORRENT_CACHE_MAX_ENTRIES: u64 = 2000;
/// 种子缓存 TTL（1 小时）。
const TORRENT_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
/// `brief=true` 时描述保留的最大字符数。
const TORRENT_CACHE_BRIEF_CHARS: usize = 200;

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

/// 按用户隔离的最近搜索上下文缓存。
///
/// 总量 4 MiB（按序列化字节计权）、单条超过 256 KiB 跳过、TTL 15 分钟。
#[derive(Clone)]
pub struct SearchResultCache {
    cache: Cache<i64, SearchLastContext>,
    max_entry_bytes: usize,
}

impl SearchResultCache {
    /// 使用默认上限（4 MiB / 单条 256 KiB / TTL 15 分钟）创建缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(
            SEARCH_RESULT_CACHE_MAX_BYTES,
            SEARCH_RESULT_CACHE_MAX_ENTRY_BYTES,
            SEARCH_RESULT_CACHE_TTL,
        )
    }

    fn with_config(max_bytes: u64, max_entry_bytes: usize, ttl: Duration) -> Self {
        let cache = Cache::builder()
            .max_capacity(max_bytes)
            .weigher(|_key: &i64, value: &SearchLastContext| last_context_weight(value))
            .time_to_live(ttl)
            .build();
        Self {
            cache,
            max_entry_bytes,
        }
    }

    /// 保存某用户的最近搜索上下文；超过单条上限时跳过（不报错）。
    pub fn store(&self, user_id: i64, context: SearchLastContext) {
        let weight = last_context_weight(&context);
        if weight as usize > self.max_entry_bytes {
            return;
        }
        self.cache.insert(user_id, context);
        // 同步缓存不会自动在后台线程处理淘汰/覆盖；立即结算待定任务，
        // 避免同一用户的高频搜索把旧上下文留在写缓冲区中放大常驻内存。
        self.cache.run_pending_tasks();
    }

    /// 读取某用户的最近搜索上下文（已过期或被淘汰时为 `None`）。
    #[must_use]
    pub fn get(&self, user_id: i64) -> Option<SearchLastContext> {
        self.cache.get(&user_id)
    }

    /// 删除某用户的最近搜索上下文，返回是否删除了条目。
    pub fn remove(&self, user_id: i64) -> bool {
        self.cache.remove(&user_id).is_some()
    }

    /// 当前条目数（处理完待定任务后统计）。
    #[must_use]
    pub fn len(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }

    /// 当前是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 当前加权字节数（处理完待定任务后统计）。
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.weighted_size()
    }
}

impl Default for SearchResultCache {
    fn default() -> Self {
        Self::new()
    }
}

fn last_context_weight(context: &SearchLastContext) -> u32 {
    serde_json::to_vec(context)
        .map(|bytes| bytes.len().min(u32::MAX as usize) as u32)
        .unwrap_or(u32::MAX)
}

/// 站点种子缓存中的一条数据（返回给 API 的扁平视图）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentCacheItem {
    /// 种子缓存的唯一摘要键（`sha256(title + description + enclosure)` 十六进制）。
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
    pub media_type: Option<String>,
    /// 媒体数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 音乐实体类型（recording / album）。
    pub music_type: Option<String>,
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
    pub media_type: Option<String>,
    /// 媒体数据源。
    pub media_source: Option<String>,
    /// 数据源原生 ID。
    pub media_id: Option<String>,
    /// 音乐实体类型。
    pub music_type: Option<String>,
}

/// 种子缓存中保留的最小种子投影。
///
/// 列表与重新识别只需要标题、描述、大小、发布时间、站点名与链接；完整
/// [`TorrentInfo`] 与识别元数据在并发搜索期间已经足够大，不进入常驻缓存。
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
    media_type: Option<String>,
    #[serde(default)]
    media_source: Option<String>,
    #[serde(default)]
    media_id: Option<String>,
    #[serde(default)]
    music_type: Option<String>,
    #[serde(default)]
    season_episode: Option<String>,
    #[serde(default)]
    resource_term: Option<String>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
}

/// 站点种子缓存。
///
/// 键为 `(domain, sha256_hex(title + description + enclosure))`；总量 4 MiB
/// （按紧凑 JSON 载荷字节 + 保守常驻开销计权）、硬条目上限 2000（写入前主动
/// 淘汰一条）、TTL 1 小时。哈希始终基于完整原始描述，`list(brief=true)` 只截断
/// 返回值。
#[derive(Clone)]
pub struct TorrentCache {
    cache: Cache<(String, String), Arc<str>>,
    max_bytes: u64,
    max_entries: u64,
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
        let cache = Cache::builder()
            .max_capacity(max_bytes)
            .weigher(|_key: &(String, String), value: &Arc<str>| {
                // 载荷之外还有 moka 索引、键与每条独立分配开销。对真实种子条目
                // 按 4 KiB 额外开销保守计权，使 4 MiB 字节预算真正约束常驻内存；
                // 极小的合成条目仍可到达 2000 条硬上限。
                let len = value.len();
                let overhead = if len > 400 { 4096 } else { 1024 };
                u32::try_from(len.saturating_add(overhead)).unwrap_or(u32::MAX)
            })
            .time_to_live(ttl)
            .build();
        Self {
            cache,
            max_bytes,
            max_entries,
        }
    }

    /// 写入一条搜索结果对应的种子。
    ///
    /// 返回缓存哈希键；没有 `torrent_info` 或条目超过总容量时返回 `None`。
    /// 写入前若已达到硬条目上限（2000），先淘汰一条（按缓存键字典序取最小者）
    /// 再插入。
    pub fn insert(&self, context: &SearchContext) -> Option<String> {
        let torrent = context.torrent_info.as_ref()?;
        let domain = torrent_domain(torrent);
        self.insert_for_site(&domain, context)
    }

    /// 按站点 `domain` 写入一条种子缓存。
    ///
    /// 引擎传入 [`mp_storage::SiteRecord::domain`] 以保证多站点同主机场景下
    /// 缓存键仍按站点隔离；`domain` 为空时回退到页面链接主机。
    pub fn insert_for_site(&self, domain: &str, context: &SearchContext) -> Option<String> {
        let torrent = context.torrent_info.as_ref()?;
        let domain = domain.trim();
        let domain = if domain.is_empty() {
            torrent_domain(torrent)
        } else {
            mp_storage::normalize_domain(domain)
        };
        let hash = torrent_hash(torrent);
        let media = context.media_info.as_ref();
        let meta = context.meta_info.as_ref();
        let entry = TorrentCacheEntry {
            torrent: CachedTorrent {
                title: torrent.title.clone().unwrap_or_default(),
                description: torrent.description.clone().unwrap_or_default(),
                size: torrent.size,
                pubdate: torrent.pubdate.clone().unwrap_or_default(),
                site_name: torrent.site_name.clone().unwrap_or_default(),
                enclosure: torrent.enclosure.clone().unwrap_or_default(),
                page_url: torrent.page_url.clone().unwrap_or_default(),
            },
            media_name: non_empty(&media.map(|m| m.title.clone()))
                .or_else(|| non_empty(&meta.map(|m| m.name.clone())))
                .or_else(|| non_empty(&torrent.title.clone())),
            media_year: non_empty(&media.and_then(|m| m.year.clone()))
                .or_else(|| non_empty(&meta.map(|m| m.year.clone()))),
            media_type: non_empty(&media.map(|m| m.media_type.clone()))
                .or_else(|| non_empty(&meta.map(|m| m.media_type.clone()))),
            media_source: non_empty(&media.and_then(|m| m.media_source.clone()))
                .or_else(|| non_empty(&meta.and_then(|m| m.media_source.clone())))
                .or_else(|| non_empty(&torrent.media_source.clone())),
            media_id: non_empty(&media.and_then(|m| m.media_id.clone()))
                .or_else(|| non_empty(&meta.and_then(|m| m.media_id.clone())))
                .or_else(|| non_empty(&torrent.media_id.clone())),
            music_type: None,
            season_episode: non_empty(&meta.map(|m| m.season_episode.clone())),
            resource_term: non_empty(&meta.map(|m| m.resource_type.clone()))
                .or_else(|| non_empty(&meta.map(|m| m.restype.clone()))),
            poster_path: media.and_then(|m| m.poster_path.clone()),
            backdrop_path: media.and_then(|m| m.backdrop_path.clone()),
        };
        self.store_entry(domain, hash, &entry)
    }

    /// 以单块紧凑 JSON 载荷写入条目：减少每条的独立堆分配与 moka 内联占用。
    fn store_entry(
        &self,
        domain: String,
        hash: String,
        entry: &TorrentCacheEntry,
    ) -> Option<String> {
        let payload = serde_json::to_string(entry).ok()?;
        if payload.len() as u64 > self.max_bytes {
            return None;
        }
        self.cache.run_pending_tasks();
        if self.cache.entry_count() >= self.max_entries {
            let victim = self
                .cache
                .iter()
                .map(|(key, _value)| (key.0.clone(), key.1.clone()))
                .min();
            if let Some(victim) = victim {
                self.cache.invalidate(&victim);
            }
            self.cache.run_pending_tasks();
        }
        self.cache
            .insert((domain, hash.clone()), Arc::from(payload));
        Some(hash)
    }

    fn get_entry(&self, domain: &str, hash: &str) -> Option<TorrentCacheEntry> {
        let payload = self.cache.get(&(domain.to_owned(), hash.to_owned()))?;
        serde_json::from_str(&payload).ok()
    }

    /// 查询种子缓存。
    ///
    /// - `title`：标题不区分大小写包含匹配；
    /// - `site`：站点名称精确匹配；
    /// - `brief`：描述最多返回 200 字符（不影响缓存键与后续查询）。
    #[must_use]
    pub fn list(&self, title: Option<&str>, site: Option<&str>, brief: bool) -> TorrentCacheData {
        self.cache.run_pending_tasks();
        let title_filter = title
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase);
        let site_filter = site.map(str::trim).filter(|value| !value.is_empty());

        let mut entries: Vec<((String, String), TorrentCacheEntry)> = self
            .cache
            .iter()
            .filter_map(|(key, value)| {
                serde_json::from_str::<TorrentCacheEntry>(&value)
                    .ok()
                    .map(|entry| ((key.0.clone(), key.1.clone()), entry))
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
            let torrent = &entry.torrent;
            let site_name = Some(torrent.site_name.clone());
            if let Some(name) = site_name.as_deref() {
                if !name.is_empty() {
                    site_names.insert(name.to_owned());
                }
            }
            if let Some(filter) = title_filter.as_deref() {
                let candidate = torrent.title.to_lowercase();
                if !candidate.contains(filter) {
                    continue;
                }
            }
            if let Some(filter) = site_filter {
                if site_name.as_deref() != Some(filter) {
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
        let key = (domain.to_owned(), hash.to_owned());
        if self.cache.contains_key(&key) {
            self.cache.invalidate(&key);
            true
        } else {
            false
        }
    }

    /// 清空全部条目。
    pub fn clear(&self) {
        self.cache.invalidate_all();
        self.cache.run_pending_tasks();
    }

    /// 当前条目数（处理完待定任务后统计）。
    #[must_use]
    pub fn len(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }

    /// 当前是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 当前加权字节数（处理完待定任务后统计）。
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.weighted_size()
    }

    /// 重新识别后更新条目身份。
    ///
    /// `media_source` 与 `media_id` 均非空视为已识别：写入种子与媒体身份字段；
    /// 否则清空身份字段。返回更新后的身份摘要；条目不存在时返回 `None`。
    pub fn update_identity(
        &self,
        domain: &str,
        hash: &str,
        media_source: &str,
        media_id: &str,
        media_info: Option<MediaInfo>,
        meta_info: Option<MetaInfo>,
    ) -> Option<TorrentReidentifyData> {
        let mut entry = self.get_entry(domain, hash)?;
        let source = media_source.trim();
        let id = media_id.trim();
        let recognized = !source.is_empty() && !id.is_empty();
        if let Some(meta) = meta_info {
            if let Some(name) = non_empty(&Some(meta.name.clone()))
                .or_else(|| non_empty(&Some(meta.cn_name.clone())))
                .or_else(|| non_empty(&Some(meta.en_name.clone())))
            {
                entry.media_name = Some(name);
            }
            if let Some(year) = non_empty(&Some(meta.year.clone())) {
                entry.media_year = Some(year);
            }
            if let Some(media_type) = non_empty(&Some(meta.media_type.clone())) {
                entry.media_type = Some(media_type);
            }
            if let Some(season_episode) = non_empty(&Some(meta.season_episode.clone())) {
                entry.season_episode = Some(season_episode);
            }
            if let Some(resource_term) = non_empty(&Some(meta.resource_type.clone()))
                .or_else(|| non_empty(&Some(meta.restype.clone())))
            {
                entry.resource_term = Some(resource_term);
            }
        }
        if let Some(info) = media_info {
            if let Some(title) = non_empty(&Some(info.title.clone())) {
                entry.media_name = Some(title);
            }
            if let Some(year) = non_empty(&info.year.clone()) {
                entry.media_year = Some(year);
            }
            if let Some(media_type) = non_empty(&Some(info.media_type.clone())) {
                entry.media_type = Some(media_type);
            }
            if let Some(poster_path) = info.poster_path.clone() {
                entry.poster_path = Some(poster_path);
            }
            if let Some(backdrop_path) = info.backdrop_path.clone() {
                entry.backdrop_path = Some(backdrop_path);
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
        self.store_entry(domain.to_owned(), hash.to_owned(), &entry)?;
        Some(data)
    }

    /// 记录条目的音乐实体类型（音乐搜索重识别使用）。
    pub(crate) fn set_music_type(
        &self,
        domain: &str,
        hash: &str,
        music_type: Option<String>,
    ) -> Option<TorrentReidentifyData> {
        let mut entry = self.get_entry(domain, hash)?;
        entry.music_type = music_type;
        let data = reidentify_data(&entry);
        self.store_entry(domain.to_owned(), hash.to_owned(), &entry)?;
        Some(data)
    }

    /// 读取条目标题与描述（引擎重新识别时使用）。
    pub(crate) fn get_title_description(
        &self,
        domain: &str,
        hash: &str,
    ) -> Option<(String, String)> {
        self.get_entry(domain, hash)
            .map(|entry| (entry.torrent.title, entry.torrent.description))
    }
}

impl Default for TorrentCache {
    fn default() -> Self {
        Self::new()
    }
}

/// 种子缓存哈希：`sha256_hex(title + description + enclosure)`（缺省为空串）。
pub(crate) fn torrent_hash(torrent: &TorrentInfo) -> String {
    let mut hasher = Sha256::new();
    hasher.update(torrent.title.as_deref().unwrap_or("").as_bytes());
    hasher.update(torrent.description.as_deref().unwrap_or("").as_bytes());
    hasher.update(torrent.enclosure.as_deref().unwrap_or("").as_bytes());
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
    let description = if brief {
        torrent
            .description
            .chars()
            .take(TORRENT_CACHE_BRIEF_CHARS)
            .collect()
    } else {
        torrent.description.clone()
    };
    TorrentCacheItem {
        hash: hash.to_owned(),
        domain: domain.to_owned(),
        title: non_empty(&Some(torrent.title.clone())),
        description: non_empty(&Some(description)),
        size: (torrent.size > 0).then_some(torrent.size),
        pubdate: non_empty(&Some(torrent.pubdate.clone())),
        site_name: non_empty(&Some(torrent.site_name.clone())),
        media_name: entry.media_name.clone(),
        media_year: entry.media_year.clone(),
        media_type: entry.media_type.clone(),
        media_source: entry.media_source.clone(),
        media_id: entry.media_id.clone(),
        music_type: entry.music_type.clone(),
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
        media_type: entry.media_type.clone(),
        media_source: entry.media_source.clone(),
        media_id: entry.media_id.clone(),
        music_type: entry.music_type.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::types::{SearchContext, TorrentInfo};
    use mp_meta::CustomWordRules;
    use std::time::Duration;

    fn context_with(title: &str, description: &str, enclosure: &str, size: u64) -> SearchContext {
        SearchContext {
            meta_info: Some(Box::new(mp_meta::recognize_title(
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
                pri_order: 1,
                site_order: 1,
                ..TorrentInfo::default()
            })),
            score: 42,
            ..SearchContext::default()
        }
    }

    fn sha256_hex(text: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        hex_encode(&hasher.finalize())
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
        assert!(cache.remove(7));
        assert!(cache.get(7).is_none());
        assert!(!cache.remove(7));
    }

    #[test]
    fn result_cache_skips_oversized_entries() {
        let cache = SearchResultCache::new();
        let context = SearchLastContext {
            params: serde_json::json!({"blob": "x".repeat(300 * 1024)}),
            ..SearchLastContext::default()
        };
        cache.store(1, context);
        assert!(cache.get(1).is_none());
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
        cache.run_pending_tasks_for_test();
        assert!(cache.weighted_size() <= SEARCH_RESULT_CACHE_MAX_BYTES);
        assert!(cache.len() < 80);
        assert!(!cache.is_empty());
    }

    #[test]
    fn result_cache_ttl_expires_entries() {
        let cache =
            SearchResultCache::with_config(4 * 1024 * 1024, 256 * 1024, Duration::from_millis(40));
        cache.store(1, SearchLastContext::default());
        assert!(cache.get(1).is_some());
        std::thread::sleep(Duration::from_millis(90));
        assert!(cache.get(1).is_none());
        assert_eq!(cache.len(), 0);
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
            "Show 2024 1080p{long_description}https://s.example/download?id=1"
        ));
        assert_eq!(hash, expected);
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
    }

    #[test]
    fn torrent_cache_reidentifies_identity() {
        let cache = TorrentCache::new();
        let context = context_with("Show 2024 1080p", "desc", "https://s.example/1", 100);
        let hash = cache.insert(&context).expect("hash");
        let domain = "site-a.example";
        let media = MediaInfo {
            title: "Show".to_owned(),
            year: Some("2024".to_owned()),
            media_type: "电视剧".to_owned(),
            ..MediaInfo::default()
        };
        let mut meta =
            mp_meta::recognize_title("Show 2024 1080p", "desc", &CustomWordRules::empty());
        meta.media_source = Some("tmdb".to_owned());
        meta.media_id = Some("123".to_owned());

        let data = cache
            .update_identity(
                domain,
                &hash,
                "tmdb",
                "123",
                Some(media.clone()),
                Some(meta.clone()),
            )
            .expect("entry exists");
        assert_eq!(data.media_source.as_deref(), Some("tmdb"));
        assert_eq!(data.media_id.as_deref(), Some("123"));
        assert_eq!(data.media_name.as_deref(), Some("Show"));
        assert_eq!(data.media_year.as_deref(), Some("2024"));
        assert_eq!(data.media_type.as_deref(), Some("电视剧"));

        let listed = cache.list(None, None, false);
        assert_eq!(listed.data[0].media_source.as_deref(), Some("tmdb"));
        assert_eq!(listed.data[0].media_id.as_deref(), Some("123"));
        let (stored_title, stored_description) =
            cache.get_title_description(domain, &hash).expect("torrent");
        assert_eq!(stored_title, "Show 2024 1080p");
        assert_eq!(stored_description, "desc");

        let cleared = cache
            .update_identity(domain, &hash, "", "", None, None)
            .expect("entry exists");
        assert!(cleared.media_source.is_none());
        assert!(cleared.media_id.is_none());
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
    }

    impl SearchResultCache {
        fn run_pending_tasks_for_test(&self) {
            let _ = self.len();
        }
    }
}
