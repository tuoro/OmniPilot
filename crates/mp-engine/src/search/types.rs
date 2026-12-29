//! 搜索子系统公开数据模型。

use std::fmt;
use std::sync::Arc;

use mp_clients::MediaInfo;
use mp_meta::MetaInfo;
use serde::{Deserialize, Serialize};

fn default_source() -> String {
    "unknown".to_owned()
}

fn default_true() -> bool {
    true
}

/// 脱敏 URL 查询参数：保留 URL 主体，`?` 之后的全部内容替换为 `[REDACTED]`。
///
/// 仅用于 `Debug` 输出，避免调试日志泄露站点 passkey / 签名等查询凭据。
fn redact_url_query(raw: &str) -> String {
    match raw.split_once('?') {
        Some((base, _)) => format!("{base}?[REDACTED]"),
        None => raw.to_owned(),
    }
}

/// 搜索种子信息（v3 字段子集）。
///
/// 与上游 `TorrentInfo` 对齐，但**不包含** `site_cookie` / `site_ua`：站点凭据
/// 只存在于 [`mp_storage::SiteRecord`]，绝不进入搜索结果或缓存。
///
/// `Debug` 为手写实现：`enclosure` / `page_url` 的查询参数值脱敏为
/// `[REDACTED]`，保留 URL 主体。
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentInfo {
    /// 站点主键。
    pub site: Option<i64>,
    /// 站点名称。
    pub site_name: Option<String>,
    /// 站点是否使用代理。
    pub site_proxy: bool,
    /// 站点搜索优先级（数值越小越靠前）。
    pub site_order: i64,
    /// 站点绑定的下载器名称。
    pub site_downloader: Option<String>,
    /// 种子名称。
    pub title: Option<String>,
    /// 种子副标题/描述。
    pub description: Option<String>,
    /// 种子页面声明的媒体来源。
    pub media_source: Option<String>,
    /// 媒体来源内的原生 ID。
    pub media_id: Option<String>,
    /// 种子下载链接。
    pub enclosure: Option<String>,
    /// 详情页面地址。
    pub page_url: Option<String>,
    /// 种子包含的文件总大小（字节）。
    pub size: u64,
    /// 做种者数量。
    pub seeders: u32,
    /// 下载者数量。
    pub peers: u32,
    /// 完成者数量。
    pub grabs: u32,
    /// 发布时间文本。
    pub pubdate: Option<String>,
    /// 已过时间文本。
    pub date_elapsed: Option<String>,
    /// 免费截止时间文本。
    pub freedate: Option<String>,
    /// 上传统计倍率。
    pub uploadvolumefactor: Option<f64>,
    /// 下载统计倍率（0 表示免费，0.5 表示半价）。
    pub downloadvolumefactor: Option<f64>,
    /// 是否存在下载后做种义务（H&R）。
    pub hit_and_run: bool,
    /// 种子标签。
    pub labels: Vec<String>,
    /// 种子优先级（与站点优先级同义，数值越小越靠前）。
    pub pri_order: i64,
    /// 种子分类（电影/电视剧/音乐）。
    pub category: Option<String>,
    /// 促销展示文本。
    pub volume_factor: Option<String>,
    /// 剩余免费时间文本。
    pub freedate_diff: Option<String>,
}

impl fmt::Debug for TorrentInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TorrentInfo")
            .field("site", &self.site)
            .field("site_name", &self.site_name)
            .field("site_proxy", &self.site_proxy)
            .field("site_order", &self.site_order)
            .field("site_downloader", &self.site_downloader)
            .field("title", &self.title)
            .field("description", &self.description)
            .field("media_source", &self.media_source)
            .field("media_id", &self.media_id)
            .field(
                "enclosure",
                &self.enclosure.as_deref().map(redact_url_query),
            )
            .field("page_url", &self.page_url.as_deref().map(redact_url_query))
            .field("size", &self.size)
            .field("seeders", &self.seeders)
            .field("peers", &self.peers)
            .field("grabs", &self.grabs)
            .field("pubdate", &self.pubdate)
            .field("date_elapsed", &self.date_elapsed)
            .field("freedate", &self.freedate)
            .field("uploadvolumefactor", &self.uploadvolumefactor)
            .field("downloadvolumefactor", &self.downloadvolumefactor)
            .field("hit_and_run", &self.hit_and_run)
            .field("labels", &self.labels)
            .field("pri_order", &self.pri_order)
            .field("category", &self.category)
            .field("volume_factor", &self.volume_factor)
            .field("freedate_diff", &self.freedate_diff)
            .finish()
    }
}

/// 确定性评分明细。
///
/// 每个分量独立计分，`total` 为全部分量之和；`reasons` 按固定顺序记录
/// 每个分量的来源与取值，便于解释与排序。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScoreBreakdown {
    /// 分辨率得分（2160p/4K > 1080p > 720p > SD）。
    pub resolution: i64,
    /// 片源得分（Remux > BluRay > WEB-DL > WEBRip > HDTV）。
    pub source: i64,
    /// HDR 得分（Dolby Vision > HDR10+ > HDR）。
    pub hdr: i64,
    /// 语言/字幕得分（中字/国语/粤语）。
    pub language: i64,
    /// 促销得分（2xFree > Free > 50% > 30% > normal）。
    pub promotion: i64,
    /// 健康度得分（`log2(seeders + 1)` 平滑加成；0 做种重罚）。
    pub health: i64,
    /// 站点优先级得分（数值越小得分越高）。
    pub site_priority: i64,
    /// H&R 惩罚（有做种义务时为负）。
    pub hit_and_run: i64,
    /// 全部分量之和。
    pub total: i64,
    /// 逐分量解释（固定顺序）。
    pub reasons: Vec<String>,
}

/// 单条搜索结果上下文。
///
/// 字段对齐 v3 `Context` 的搜索相关子集：本地识别元数据、目标媒体信息、
/// 种子信息、匹配状态与确定性评分。`media_info` 使用 `Arc` 在站点间共享。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchContext {
    /// 本地识别得到的元信息。
    pub meta_info: Option<Box<MetaInfo>>,
    /// 媒体信息；标题搜索为空，媒体搜索为目标媒体回填（站点间共享同一 `Arc`）。
    pub media_info: Option<Arc<MediaInfo>>,
    /// 种子信息。
    pub torrent_info: Option<Box<TorrentInfo>>,
    /// 候选资源来源（`search` / `rss` / `spider` / `unknown`）。
    pub resource_source: String,
    /// 候选匹配来源（媒体来源枚举值 / `title` / `unknown`）。
    pub match_source: String,
    /// 候选自身是否已经识别出有效媒体 ID。
    pub candidate_recognized: bool,
    /// 当前 `media_info` 是否为目标媒体回填。
    pub media_info_is_target: bool,
    /// 资源匹配状态（`matched` / `rejected` / `candidate`）。
    pub match_status: Option<String>,
    /// 资源匹配或未匹配的原因代码。
    pub match_reason: Option<String>,
    /// 确定性评分总分（等于 `score_breakdown.total`）。
    pub score: i64,
    /// 确定性评分明细。
    pub score_breakdown: Option<Box<ScoreBreakdown>>,
}

impl Default for SearchContext {
    fn default() -> Self {
        Self {
            meta_info: None,
            media_info: None,
            torrent_info: None,
            resource_source: default_source(),
            match_source: default_source(),
            candidate_recognized: false,
            media_info_is_target: false,
            match_status: None,
            match_reason: None,
            score: 0,
            score_breakdown: None,
        }
    }
}

/// 单页 SSE 的来源结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchSourcePage {
    /// 不透明的来源标识，客户端不解析。
    pub source: String,
    /// 站点名称。
    pub site_name: Option<String>,
    /// 本次请求的页号（从 0 开始）。
    pub page: u32,
    /// 是否允许继续请求（成功后翻页、失败后重试）。
    pub can_continue: bool,
    /// 本页请求失败的安全错误码（如 `timeout` / `http_error`），不含上游原文。
    pub error: Option<String>,
}

/// 本次请求实际调度的来源事实。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDiagnosticSite {
    /// 站点主键。
    pub site_id: Option<i64>,
    /// 站点名称。
    pub site_name: String,
    /// 是否实际发起过该来源请求（熔断冷却跳过时为 `false`）。
    pub attempted: bool,
    /// 来源结果：`success` / `empty` / `error` / `cooldown` / `unknown`。
    pub outcome: String,
    /// 来源报告的原始资源数。
    pub raw_count: usize,
}

/// 当前页处理的候选与最终保留数量。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDiagnosticCounts {
    /// 来源返回并交给本次过滤匹配的候选数。
    pub candidates: usize,
    /// 完成过滤、匹配与去重后的结果数（分页切片前）。
    pub retained: usize,
}

/// 有实际过滤证据的资源拒绝计数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDiagnosticRejection {
    /// 稳定原因代码（如 `site_filter` / `duplicate` / `title_mismatch`）。
    pub code: String,
    /// 该阶段排除的候选数。
    pub count: usize,
}

/// 配置适用性或来源请求警告（不计入资源拒绝数）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDiagnosticWarning {
    /// 稳定警告代码（如 `site_filter_invalid` / `provider_error`）。
    pub code: String,
    /// 可选的安全摘要（绝不包含上游原始响应体/错误原文/凭据）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// 相关站点主键。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_id: Option<i64>,
    /// 相关站点名称。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    /// 相关规则组名称（规则类警告使用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_group: Option<String>,
    /// 规则配置错误涉及的完整 ID（无相关 ID 时省略）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rule_ids: Vec<String>,
}

/// 单个站点的请求耗时事实。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDiagnosticTiming {
    /// 站点主键。
    pub site_id: Option<i64>,
    /// 站点名称。
    pub site_name: String,
    /// 该站点请求耗时（毫秒，不含信号量排队时间）。
    pub elapsed_ms: u64,
    /// 来源结果（`success` / `empty` / `error` / `cooldown`）。
    pub outcome: String,
}

/// 与一次搜索结果绑定的诊断快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDiagnostics {
    /// 诊断契约版本（固定为 1）。
    pub version: u32,
    /// 本轮搜索的不透明标识。
    pub search_id: String,
    /// 诊断范围（`search`）。
    pub scope: String,
    /// 本次实际调度的来源（按完成顺序）。
    pub searched_sites: Vec<SearchDiagnosticSite>,
    /// 当前处理范围的候选数与保留数。
    pub stage_counts: SearchDiagnosticCounts,
    /// 有证据的资源拒绝原因与数量（按代码排序）。
    pub rejection_reasons: Vec<SearchDiagnosticRejection>,
    /// 规则适用性和来源状态警告。
    pub warnings: Vec<SearchDiagnosticWarning>,
    /// 各站点请求耗时。
    pub site_timings: Vec<SearchDiagnosticTiming>,
}

impl Default for SearchDiagnostics {
    fn default() -> Self {
        Self {
            version: 1,
            search_id: String::new(),
            scope: "search".to_owned(),
            searched_sites: Vec::new(),
            stage_counts: SearchDiagnosticCounts::default(),
            rejection_reasons: Vec::new(),
            warnings: Vec::new(),
            site_timings: Vec::new(),
        }
    }
}

/// 流式搜索事件。
///
/// 序列化为 `{"type": "start" | "site" | "result" | "done" | "error", ...}`：
/// `Start` → `start`、`Site` → `site`、`SiteResults` → `result`、`Done` → `done`、
/// `Error` → `error`。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SearchStreamEvent {
    /// 搜索开始，声明本轮调度的站点总数。
    Start {
        /// 本轮搜索标识。
        search_id: String,
        /// 诊断范围（`search`）。
        scope: String,
        /// 本轮调度的站点总数。
        total_sites: usize,
    },
    /// 某站点请求完成（先于对应的 `SiteResults` 事件）。
    Site {
        /// 该站点的来源页摘要。
        page: SearchSourcePage,
        /// 该站点请求耗时（毫秒）。
        elapsed_ms: u64,
        /// 该站点返回的原始资源数。
        raw_count: usize,
    },
    /// 某站点的处理结果与截至当前的诊断快照。
    #[serde(rename = "result")]
    SiteResults {
        /// 该站点的来源页摘要。
        site: SearchSourcePage,
        /// 该站点经过滤、匹配与站内去重后的结果（按评分排序）。
        results: Vec<SearchContext>,
        /// 截至当前的诊断快照。
        diagnostics: SearchDiagnostics,
    },
    /// 全部站点完成，携带最终排序/去重后的结果与完整诊断。
    Done {
        /// 本轮搜索标识。
        search_id: String,
        /// 最终结果（按 `page`/`count` 切片后）。
        results: Vec<SearchContext>,
        /// 完整诊断快照。
        diagnostics: SearchDiagnostics,
    },
    /// 终态错误（初始化失败、总 deadline 超时等）；仅安全摘要。
    Error {
        /// 稳定错误码（如 `search_timeout` / `storage_error` / `timeout`）。
        code: String,
        /// 安全错误摘要（不含上游原始响应体/错误原文/凭据）。
        message: String,
    },
}

/// 标题搜索请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchQuery {
    /// 搜索关键词（可为空，表示站点默认列表）。
    pub keyword: String,
    /// 媒体类型过滤（`电影` / `电视剧` 等）。
    pub mtype: Option<String>,
    /// 站点页号（从 0 开始，由索引器映射到站点 page_base）。
    pub page: u32,
    /// 仅搜索这些站点主键；`None` 表示全部启用站点。
    pub site_ids: Option<Vec<i64>>,
    /// 当前用户主键；提供时会把最近搜索结果写入缓存。
    pub user_id: Option<i64>,
    /// 客户端手动翻页（由 server 传递；引擎不改变语义）。
    pub manual_paging: Option<bool>,
    /// 调用来源标识（由 server 传递；引擎不改变语义）。
    pub source: Option<String>,
    /// 是否保留 `candidate` 匹配状态的资源（默认 `true`）。
    pub include_candidates: bool,
    /// 音乐实体类型（由 server 传递；引擎不改变语义）。
    pub music_type: Option<String>,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            keyword: String::new(),
            mtype: None,
            page: 0,
            site_ids: None,
            user_id: None,
            manual_paging: None,
            source: None,
            include_candidates: default_true(),
            music_type: None,
        }
    }
}

/// 精确媒体搜索请求。
///
/// `page` / `count` 是 API 集合分页（`page` 从 1 开始，`count == 0` 表示不切片）；
/// 站点抓取页始终使用 `site_page`（从 0 开始）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaSearchQuery {
    /// 媒体来源内的原生 ID。
    pub media_id: String,
    /// 媒体来源（`tmdb` / `douban` 等）。
    pub media_source: String,
    /// 媒体类型提示（`电影` / `电视剧`）。
    pub mtype: Option<String>,
    /// 搜索区域（`title` 或 `imdbid`）。
    pub area: Option<String>,
    /// 目标季号（电视剧）。
    pub season: Option<u32>,
    /// 仅搜索这些站点主键；`None` 表示全部启用站点。
    pub site_ids: Option<Vec<i64>>,
    /// API 集合分页页号（从 1 开始；默认 1）。
    pub page: u32,
    /// API 集合分页每页条数；`0` 表示不切片（默认 0）。
    pub count: u32,
    /// 站点抓取页号（从 0 开始；默认 0）。
    pub site_page: u32,
    /// 当前用户主键；提供时会把最近搜索结果写入缓存。
    pub user_id: Option<i64>,
    /// 客户端手动翻页（由 server 传递；引擎不改变语义）。
    pub manual_paging: Option<bool>,
    /// 调用来源标识（由 server 传递；引擎不改变语义）。
    pub source: Option<String>,
    /// 是否保留 `candidate` 匹配状态的资源（默认 `true`）。
    pub include_candidates: bool,
    /// 音乐实体类型（由 server 传递；引擎不改变语义）。
    pub music_type: Option<String>,
}

impl Default for MediaSearchQuery {
    fn default() -> Self {
        Self {
            media_id: String::new(),
            media_source: String::new(),
            mtype: None,
            area: None,
            season: None,
            site_ids: None,
            page: 1,
            count: 0,
            site_page: 0,
            user_id: None,
            manual_paging: None,
            source: None,
            include_candidates: default_true(),
            music_type: None,
        }
    }
}

/// 一次性搜索的最终结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchOutcome {
    /// 本轮搜索标识。
    pub search_id: String,
    /// 最终排序/去重后的结果（按 `page`/`count` 切片后）。
    pub results: Vec<SearchContext>,
    /// 完整诊断快照。
    pub diagnostics: SearchDiagnostics,
    /// 分页切片前的完整结果总数。
    pub total_results: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torrent_info_debug_redacts_query_values() {
        let info = TorrentInfo {
            title: Some("Show 2024 1080p".to_owned()),
            enclosure: Some(
                "https://site.example/download.php?id=7&passkey=supersecret".to_owned(),
            ),
            page_url: Some("https://site.example/details.php?id=7&sign=topsecret".to_owned()),
            ..TorrentInfo::default()
        };
        let debug = format!("{info:?}");
        assert!(!debug.contains("supersecret"));
        assert!(!debug.contains("topsecret"));
        assert!(!debug.contains("passkey"));
        assert!(debug.contains("https://site.example/download.php?[REDACTED]"));
        assert!(debug.contains("https://site.example/details.php?[REDACTED]"));
        assert!(debug.contains("Show 2024 1080p"));
    }

    #[test]
    fn torrent_info_debug_keeps_queryless_urls() {
        let info = TorrentInfo {
            enclosure: Some("https://site.example/download/7".to_owned()),
            ..TorrentInfo::default()
        };
        assert!(format!("{info:?}").contains("https://site.example/download/7"));
    }

    #[test]
    fn stream_events_serialize_with_type_tag() {
        let start = SearchStreamEvent::Start {
            search_id: "s1".to_owned(),
            scope: "search".to_owned(),
            total_sites: 2,
        };
        let value = serde_json::to_value(&start).expect("serializes");
        assert_eq!(value["type"], "start");
        assert_eq!(value["total_sites"], 2);

        let site = SearchStreamEvent::Site {
            page: SearchSourcePage::default(),
            elapsed_ms: 3,
            raw_count: 1,
        };
        assert_eq!(
            serde_json::to_value(&site).expect("serializes")["type"],
            "site"
        );

        let results = SearchStreamEvent::SiteResults {
            site: SearchSourcePage::default(),
            results: Vec::new(),
            diagnostics: SearchDiagnostics::default(),
        };
        assert_eq!(
            serde_json::to_value(&results).expect("serializes")["type"],
            "result"
        );

        let done = SearchStreamEvent::Done {
            search_id: "s1".to_owned(),
            results: Vec::new(),
            diagnostics: SearchDiagnostics::default(),
        };
        assert_eq!(
            serde_json::to_value(&done).expect("serializes")["type"],
            "done"
        );

        let error = SearchStreamEvent::Error {
            code: "search_timeout".to_owned(),
            message: "search deadline exceeded".to_owned(),
        };
        let value = serde_json::to_value(&error).expect("serializes");
        assert_eq!(value["type"], "error");
        assert_eq!(value["code"], "search_timeout");
    }

    #[test]
    fn query_defaults_match_paging_contract() {
        let media: MediaSearchQuery = serde_json::from_str("{}").expect("defaults deserialize");
        assert_eq!(media.page, 1);
        assert_eq!(media.count, 0);
        assert_eq!(media.site_page, 0);
        assert!(media.include_candidates);
        let title: SearchQuery = serde_json::from_str("{}").expect("defaults deserialize");
        assert!(title.include_candidates);
        assert_eq!(title.page, 0);
        assert_eq!(title.manual_paging, None);
        assert_eq!(title.source, None);
        assert_eq!(title.music_type, None);
    }
}
