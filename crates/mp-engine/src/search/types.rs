//! 搜索子系统公开数据模型。

use mp_clients::MediaInfo;
use mp_meta::MetaInfo;
use serde::{Deserialize, Serialize};

fn default_source() -> String {
    "unknown".to_owned()
}

/// 搜索种子信息（v3 字段子集）。
///
/// 与上游 `TorrentInfo` 对齐，但**不包含** `site_cookie` / `site_ua`：站点凭据
/// 只存在于 [`mp_storage::SiteRecord`]，绝不进入搜索结果或缓存。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
/// 种子信息、匹配状态与确定性评分。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchContext {
    /// 本地识别得到的元信息。
    pub meta_info: Option<Box<MetaInfo>>,
    /// 媒体信息；标题搜索为空，媒体搜索为目标媒体回填。
    pub media_info: Option<Box<MediaInfo>>,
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
    /// 本页请求失败的原因（已脱敏）。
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
    /// 完成过滤、匹配与去重后的结果数。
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
    /// 可选的人类可读说明（不含凭据与请求地址）。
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

/// 流式搜索事件（序列化为 `{ "event": "site_results", ... }` 形式）。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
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
        /// 最终结果。
        results: Vec<SearchContext>,
        /// 完整诊断快照。
        diagnostics: SearchDiagnostics,
    },
}

/// 标题搜索请求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
}

/// 精确媒体搜索请求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    /// 结果页号（从 0 开始）。
    pub page: u32,
    /// 每页条数；0 视为 1。
    pub count: u32,
    /// 当前用户主键；提供时会把最近搜索结果写入缓存。
    pub user_id: Option<i64>,
}

/// 一次性搜索的最终结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchOutcome {
    /// 本轮搜索标识。
    pub search_id: String,
    /// 最终排序/去重后的结果。
    pub results: Vec<SearchContext>,
    /// 完整诊断快照。
    pub diagnostics: SearchDiagnostics,
}
