//! 结构化资源过滤、可调评分规则与确定性排序。
//!
//! - [`ResourceFilter`]：强类型硬过滤（分辨率/片源/HDR/免费/H&R/做种/体积/
//!   关键词/站点），全部 O(n) 线性匹配，关键词与自定义规则均为大小写不敏感
//!   字面量子串匹配，绝不编译用户正则。
//! - [`ScoringWeights`] + [`CustomScoreRule`] 组成 [`PriorityProfileRules`]，
//!   权重钳制在 `[-5000, 5000]` 且使用饱和算术，绝不溢出。
//! - [`SearchSortBy`] / [`SortOrder`]：统一确定性排序，次级平局决胜为
//!   `score desc → seeders desc → title asc`。

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::search::classify;
use crate::search::types::SearchContext;

/// 白名单过滤列表单项硬上限。
pub const MAX_FILTER_LIST_ITEMS: usize = 8;
/// 关键词列表（include / exclude 各自）硬上限。
pub const MAX_FILTER_KEYWORDS: usize = 32;
/// 单个关键词最大字符数。
pub const MAX_KEYWORD_CHARS: usize = 64;
/// 过滤 CSV 参数原始字节上限。
const MAX_FILTER_CSV_BYTES: usize = 2048;
/// 过滤 CSV 参数逗号数量上限。
const MAX_FILTER_CSV_COMMAS: usize = 64;
/// `site_ids` 硬上限。
pub const MAX_FILTER_SITE_IDS: usize = 200;
/// 体积上下限（GB）。
pub const MAX_FILTER_SIZE_GB: f64 = 10_000.0;
/// 自定义加减分规则数量上限。
pub const MAX_CUSTOM_RULES: usize = 32;
/// 自定义规则标签最大字符数。
pub const MAX_RULE_LABEL_CHARS: usize = 48;
/// 自定义规则匹配模式最大字符数。
pub const MAX_RULE_PATTERN_CHARS: usize = 64;
/// 自定义规则加减分绝对值上限。
pub const MAX_RULE_DELTA: i64 = 2_000;
/// 评分权重绝对值上限。
pub const MAX_WEIGHT_ABS: i64 = 5_000;

/// 分辨率严格白名单。
pub const RESOLUTION_WHITELIST: [&str; 4] = ["2160p", "1080p", "720p", "sd"];
/// 片源严格白名单。
pub const VIDEO_SOURCE_WHITELIST: [&str; 5] = ["remux", "bluray", "web_dl", "webrip", "hdtv"];
/// HDR 严格白名单。
pub const HDR_FORMAT_WHITELIST: [&str; 4] = ["dv", "hdr10+", "hdr", "sdr"];

/// 1 GB 对应的字节数（按 1024^3 计算）。
const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// 规则校验错误（字段路径 + 人类可读说明）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRulesError {
    /// 出错字段（相对规则根，例如 `filter.resolutions`、`custom_rules[0].pattern`）。
    pub field: String,
    /// 人类可读说明。
    pub message: String,
}

impl ProfileRulesError {
    fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ProfileRulesError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ProfileRulesError {}

/// 强类型资源硬过滤条件（零正则，全部 O(n) 线性匹配）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResourceFilter {
    /// 仅保留这些分辨率（白名单：`2160p` / `1080p` / `720p` / `sd`）。
    pub resolutions: Vec<String>,
    /// 排除这些分辨率。
    pub exclude_resolutions: Vec<String>,
    /// 仅保留这些片源（白名单：`remux` / `bluray` / `web_dl` / `webrip` / `hdtv`）。
    pub video_sources: Vec<String>,
    /// 排除这些片源。
    pub exclude_video_sources: Vec<String>,
    /// 仅保留这些 HDR 格式（白名单：`dv` / `hdr10+` / `hdr` / `sdr`）。
    pub hdr_formats: Vec<String>,
    /// 排除这些 HDR 格式。
    pub exclude_hdr_formats: Vec<String>,
    /// 仅保留免费种子（`download_factor == 0.0`）。
    pub free_only: bool,
    /// 排除 H&R 种子。
    pub exclude_hr: bool,
    /// 最小做种数。
    pub min_seeders: Option<u32>,
    /// 最小体积（GB，0..=10000，有限数）。
    pub min_size_gb: Option<f64>,
    /// 最大体积（GB，0..=10000，有限数，且不小于最小体积）。
    pub max_size_gb: Option<f64>,
    /// 命中任一关键词即保留（大小写不敏感字面量子串）。
    pub include_keywords: Vec<String>,
    /// 命中任一屏蔽词即排除（大小写不敏感字面量子串）。
    pub exclude_keywords: Vec<String>,
    /// 仅保留这些站点主键（`None` 或空表示不限）。
    pub site_ids: Option<Vec<i64>>,
}

impl ResourceFilter {
    /// 是否没有任何过滤条件。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resolutions.is_empty()
            && self.exclude_resolutions.is_empty()
            && self.video_sources.is_empty()
            && self.exclude_video_sources.is_empty()
            && self.hdr_formats.is_empty()
            && self.exclude_hdr_formats.is_empty()
            && !self.free_only
            && !self.exclude_hr
            && self.min_seeders.is_none()
            && self.min_size_gb.is_none()
            && self.max_size_gb.is_none()
            && self.include_keywords.is_empty()
            && self.exclude_keywords.is_empty()
            && self.site_ids.as_ref().is_none_or(Vec::is_empty)
    }

    /// 严格校验并归一化（白名单、数量上限、体积区间、关键词小写化）。
    pub fn normalized(mut self) -> Result<Self, ProfileRulesError> {
        self.resolutions = normalize_whitelist(
            self.resolutions,
            &RESOLUTION_WHITELIST,
            "resolutions",
            MAX_FILTER_LIST_ITEMS,
        )?;
        self.exclude_resolutions = normalize_whitelist(
            self.exclude_resolutions,
            &RESOLUTION_WHITELIST,
            "exclude_resolutions",
            MAX_FILTER_LIST_ITEMS,
        )?;
        self.video_sources = normalize_whitelist(
            self.video_sources,
            &VIDEO_SOURCE_WHITELIST,
            "video_sources",
            MAX_FILTER_LIST_ITEMS,
        )?;
        self.exclude_video_sources = normalize_whitelist(
            self.exclude_video_sources,
            &VIDEO_SOURCE_WHITELIST,
            "exclude_video_sources",
            MAX_FILTER_LIST_ITEMS,
        )?;
        self.hdr_formats = normalize_whitelist(
            self.hdr_formats,
            &HDR_FORMAT_WHITELIST,
            "hdr_formats",
            MAX_FILTER_LIST_ITEMS,
        )?;
        self.exclude_hdr_formats = normalize_whitelist(
            self.exclude_hdr_formats,
            &HDR_FORMAT_WHITELIST,
            "exclude_hdr_formats",
            MAX_FILTER_LIST_ITEMS,
        )?;
        self.include_keywords = normalize_keywords(self.include_keywords, "include_keywords")?;
        self.exclude_keywords = normalize_keywords(self.exclude_keywords, "exclude_keywords")?;
        self.min_size_gb = validate_size_gb(self.min_size_gb, "min_size_gb")?;
        self.max_size_gb = validate_size_gb(self.max_size_gb, "max_size_gb")?;
        if let (Some(min), Some(max)) = (self.min_size_gb, self.max_size_gb) {
            if min > max {
                return Err(ProfileRulesError::new(
                    "min_size_gb",
                    "min_size_gb 不能大于 max_size_gb",
                ));
            }
        }
        if let Some(site_ids) = self.site_ids.take() {
            if site_ids.len() > MAX_FILTER_SITE_IDS {
                return Err(ProfileRulesError::new(
                    "site_ids",
                    format!("site_ids 最多包含 {MAX_FILTER_SITE_IDS} 个站点"),
                ));
            }
            let mut normalized: Vec<i64> = Vec::with_capacity(site_ids.len());
            for id in site_ids {
                if id <= 0 {
                    return Err(ProfileRulesError::new("site_ids", "site_ids 必须为正整数"));
                }
                if !normalized.contains(&id) {
                    normalized.push(id);
                }
            }
            if !normalized.is_empty() {
                self.site_ids = Some(normalized);
            }
        }
        Ok(self)
    }
}

fn normalize_whitelist(
    values: Vec<String>,
    whitelist: &[&str],
    field: &str,
    max_items: usize,
) -> Result<Vec<String>, ProfileRulesError> {
    if values.len() > max_items {
        return Err(ProfileRulesError::new(
            field,
            format!("{field} 最多包含 {max_items} 项"),
        ));
    }
    let mut normalized: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        let lowered = value.trim().to_ascii_lowercase();
        if !whitelist.contains(&lowered.as_str()) {
            return Err(ProfileRulesError::new(
                field,
                format!("{field} 仅支持: {}", whitelist.join(", ")),
            ));
        }
        if !normalized.contains(&lowered) {
            normalized.push(lowered);
        }
    }
    Ok(normalized)
}

fn normalize_keyword(raw: &str, field: &str) -> Result<String, ProfileRulesError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProfileRulesError::new(
            field,
            format!("{field} 关键词不能为空"),
        ));
    }
    if trimmed.chars().count() > MAX_KEYWORD_CHARS {
        return Err(ProfileRulesError::new(
            field,
            format!("{field} 单个关键词不能超过 {MAX_KEYWORD_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ProfileRulesError::new(
            field,
            format!("{field} 关键词不能包含控制字符"),
        ));
    }
    Ok(trimmed.to_lowercase())
}

fn normalize_keywords(values: Vec<String>, field: &str) -> Result<Vec<String>, ProfileRulesError> {
    if values.len() > MAX_FILTER_KEYWORDS {
        return Err(ProfileRulesError::new(
            field,
            format!("{field} 最多包含 {MAX_FILTER_KEYWORDS} 个关键词"),
        ));
    }
    let mut normalized: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        let keyword = normalize_keyword(&value, field)?;
        if !normalized.contains(&keyword) {
            normalized.push(keyword);
        }
    }
    Ok(normalized)
}

fn validate_size_gb(value: Option<f64>, field: &str) -> Result<Option<f64>, ProfileRulesError> {
    match value {
        None => Ok(None),
        Some(number) if !number.is_finite() => Err(ProfileRulesError::new(
            field,
            format!("{field} 必须为有限数值"),
        )),
        Some(number) if !(0.0..=MAX_FILTER_SIZE_GB).contains(&number) => {
            Err(ProfileRulesError::new(
                field,
                format!("{field} 必须在 0 到 {MAX_FILTER_SIZE_GB} 之间"),
            ))
        }
        Some(number) => Ok(Some(number)),
    }
}

/// 解析逗号分隔的分辨率列表（严格白名单）。
pub fn parse_resolution_list(raw: &str) -> Result<Vec<String>, String> {
    parse_whitelist_csv(
        raw,
        &RESOLUTION_WHITELIST,
        "resolution",
        MAX_FILTER_LIST_ITEMS,
    )
}

/// 解析逗号分隔的片源列表（严格白名单）。
pub fn parse_video_source_list(raw: &str) -> Result<Vec<String>, String> {
    parse_whitelist_csv(
        raw,
        &VIDEO_SOURCE_WHITELIST,
        "source",
        MAX_FILTER_LIST_ITEMS,
    )
}

/// 解析逗号分隔的 HDR 列表（严格白名单）。
pub fn parse_hdr_format_list(raw: &str) -> Result<Vec<String>, String> {
    parse_whitelist_csv(raw, &HDR_FORMAT_WHITELIST, "hdr", MAX_FILTER_LIST_ITEMS)
}

fn validate_csv_input(raw: &str, field: &str) -> Result<(), String> {
    if raw.len() > MAX_FILTER_CSV_BYTES {
        return Err(format!("{field} 不能超过 {MAX_FILTER_CSV_BYTES} 字节"));
    }
    if raw.bytes().filter(|byte| *byte == b',').count() > MAX_FILTER_CSV_COMMAS {
        return Err(format!(
            "{field} 逗号数量不能超过 {MAX_FILTER_CSV_COMMAS} 个"
        ));
    }
    Ok(())
}

fn parse_whitelist_csv(
    raw: &str,
    whitelist: &[&str],
    field: &str,
    max_items: usize,
) -> Result<Vec<String>, String> {
    validate_csv_input(raw, field)?;
    let mut values: Vec<String> = Vec::new();
    for token in raw.split(',') {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lowered = trimmed.to_ascii_lowercase();
        if !whitelist.contains(&lowered.as_str()) {
            return Err(format!("{field} 仅支持: {}", whitelist.join(", ")));
        }
        if !values.contains(&lowered) {
            values.push(lowered);
            if values.len() > max_items {
                return Err(format!("{field} 最多包含 {max_items} 项"));
            }
        }
    }
    if values.is_empty() {
        return Err(format!("{field} 不能为空"));
    }
    Ok(values)
}

/// 解析逗号分隔的关键词列表（每词 ≤ 64 字符，最多 32 个，归一为小写）。
pub fn parse_keyword_list(raw: &str) -> Result<Vec<String>, String> {
    validate_csv_input(raw, "keywords")?;
    let mut keywords: Vec<String> = Vec::new();
    for token in raw.split(',') {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > MAX_KEYWORD_CHARS {
            return Err(format!(
                "keywords 单个关键词不能超过 {MAX_KEYWORD_CHARS} 个字符"
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err("keywords 不能包含控制字符".to_owned());
        }
        let keyword = trimmed.to_lowercase();
        if !keywords.contains(&keyword) {
            keywords.push(keyword);
            if keywords.len() > MAX_FILTER_KEYWORDS {
                return Err(format!("keywords 最多包含 {MAX_FILTER_KEYWORDS} 个关键词"));
            }
        }
    }
    if keywords.is_empty() {
        return Err("keywords 不能为空".to_owned());
    }
    Ok(keywords)
}

/// 可调评分权重（所有维度钳制在 `[-5000, 5000]`）。
///
/// 默认值与旧版 `scorer.rs` 常量完全一致；反序列化时缺失字段自动使用默认值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScoringWeights {
    /// 2160p/4K 分辨率得分。
    pub resolution_2160: i64,
    /// 1080p 分辨率得分。
    pub resolution_1080: i64,
    /// 720p 分辨率得分。
    pub resolution_720: i64,
    /// SD（480p/576p/未知）分辨率得分。
    pub resolution_sd: i64,
    /// Remux 片源得分。
    pub source_remux: i64,
    /// BluRay 片源得分。
    pub source_bluray: i64,
    /// WEB-DL 片源得分。
    pub source_web_dl: i64,
    /// WEBRip 片源得分。
    pub source_webrip: i64,
    /// HDTV 片源得分。
    pub source_hdtv: i64,
    /// Dolby Vision 得分。
    pub hdr_dolby_vision: i64,
    /// HDR10+ 得分。
    pub hdr10_plus: i64,
    /// HDR10/HDR 得分。
    pub hdr_base: i64,
    /// 中文字幕得分。
    pub language_chinese_subs: i64,
    /// 国语（普通话）音轨得分。
    pub language_mandarin: i64,
    /// 粤语音轨得分。
    pub language_cantonese: i64,
    /// 2xFree 促销得分。
    pub promotion_2x_free: i64,
    /// Free 促销得分。
    pub promotion_free: i64,
    /// 50% 促销得分。
    pub promotion_50: i64,
    /// 30% 促销得分。
    pub promotion_30: i64,
    /// 零做种惩罚。
    pub health_zero_seeders: i64,
    /// 健康度加成上限。
    pub health_cap: i64,
    /// H&R 惩罚。
    pub hit_and_run: i64,
    /// 站点优先级基准分。
    pub site_priority_base: i64,
    /// 站点优先级每级扣分。
    pub site_priority_step: i64,
    /// 站点优先级得分下限。
    pub site_priority_floor: i64,
}

impl Default for ScoringWeights {
    fn default() -> Self {
        Self {
            resolution_2160: 400,
            resolution_1080: 300,
            resolution_720: 200,
            resolution_sd: 100,
            source_remux: 500,
            source_bluray: 400,
            source_web_dl: 300,
            source_webrip: 200,
            source_hdtv: 100,
            hdr_dolby_vision: 150,
            hdr10_plus: 120,
            hdr_base: 100,
            language_chinese_subs: 100,
            language_mandarin: 60,
            language_cantonese: 40,
            promotion_2x_free: 500,
            promotion_free: 400,
            promotion_50: 300,
            promotion_30: 200,
            health_zero_seeders: -300,
            health_cap: 400,
            hit_and_run: -200,
            site_priority_base: 100,
            site_priority_step: 20,
            site_priority_floor: -500,
        }
    }
}

impl ScoringWeights {
    /// 将全部维度钳制到 `[-5000, 5000]`。
    #[must_use]
    pub fn normalized(mut self) -> Self {
        for weight in [
            &mut self.resolution_2160,
            &mut self.resolution_1080,
            &mut self.resolution_720,
            &mut self.resolution_sd,
            &mut self.source_remux,
            &mut self.source_bluray,
            &mut self.source_web_dl,
            &mut self.source_webrip,
            &mut self.source_hdtv,
            &mut self.hdr_dolby_vision,
            &mut self.hdr10_plus,
            &mut self.hdr_base,
            &mut self.language_chinese_subs,
            &mut self.language_mandarin,
            &mut self.language_cantonese,
            &mut self.promotion_2x_free,
            &mut self.promotion_free,
            &mut self.promotion_50,
            &mut self.promotion_30,
            &mut self.health_zero_seeders,
            &mut self.health_cap,
            &mut self.hit_and_run,
            &mut self.site_priority_base,
            &mut self.site_priority_step,
            &mut self.site_priority_floor,
        ] {
            *weight = (*weight).clamp(-MAX_WEIGHT_ABS, MAX_WEIGHT_ABS);
        }
        self
    }
}

/// 自定义加减分条目：`pattern` 命中标题/描述/制作组后叠加 `delta`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CustomScoreRule {
    /// 展示标签（≤ 48 字符）。
    pub label: String,
    /// 大小写不敏感字面量子串（≤ 64 字符，绝不当作正则）。
    pub pattern: String,
    /// 命中后加减的分值（钳制到 `[-2000, 2000]`）。
    pub delta: i64,
}

impl CustomScoreRule {
    fn normalized(self, index: usize) -> Result<Self, ProfileRulesError> {
        let label = self.label.trim().to_owned();
        if label.is_empty() || label.chars().count() > MAX_RULE_LABEL_CHARS {
            return Err(ProfileRulesError::new(
                format!("custom_rules[{index}].label"),
                format!("label 长度须为 1 至 {MAX_RULE_LABEL_CHARS} 个字符"),
            ));
        }
        if label.chars().any(char::is_control) {
            return Err(ProfileRulesError::new(
                format!("custom_rules[{index}].label"),
                "label 不能包含控制字符",
            ));
        }
        let pattern = self.pattern.trim();
        if pattern.is_empty() || pattern.chars().count() > MAX_RULE_PATTERN_CHARS {
            return Err(ProfileRulesError::new(
                format!("custom_rules[{index}].pattern"),
                format!("pattern 长度须为 1 至 {MAX_RULE_PATTERN_CHARS} 个字符"),
            ));
        }
        if pattern.chars().any(char::is_control) {
            return Err(ProfileRulesError::new(
                format!("custom_rules[{index}].pattern"),
                "pattern 不能包含控制字符",
            ));
        }
        Ok(Self {
            label,
            pattern: pattern.to_lowercase(),
            delta: self.delta.clamp(-MAX_RULE_DELTA, MAX_RULE_DELTA),
        })
    }
}

/// 一套优先级方案的完整强类型规则（硬过滤 + 评分权重 + 自定义加减分）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PriorityProfileRules {
    /// 硬过滤条件。
    pub filter: ResourceFilter,
    /// 评分权重。
    pub weights: ScoringWeights,
    /// 自定义加减分条目。
    pub custom_rules: Vec<CustomScoreRule>,
}

impl PriorityProfileRules {
    /// 严格校验并归一化全部规则（白名单、上限、权重钳制、关键词小写化）。
    pub fn normalized(self) -> Result<Self, ProfileRulesError> {
        let filter = self.filter.normalized().map_err(|error| {
            ProfileRulesError::new(format!("filter.{}", error.field), error.message)
        })?;
        let weights = self.weights.normalized();
        if self.custom_rules.len() > MAX_CUSTOM_RULES {
            return Err(ProfileRulesError::new(
                "custom_rules",
                format!("custom_rules 最多包含 {MAX_CUSTOM_RULES} 条"),
            ));
        }
        let mut custom_rules = Vec::with_capacity(self.custom_rules.len());
        for (index, rule) in self.custom_rules.into_iter().enumerate() {
            custom_rules.push(rule.normalized(index)?);
        }
        Ok(Self {
            filter,
            weights,
            custom_rules,
        })
    }
}

/// 解析并校验存储的规则 JSON 文本（供服务端/ MCP / 订阅引擎共用）。
pub fn parse_priority_profile_rules(raw: &str) -> Result<PriorityProfileRules, ProfileRulesError> {
    let rules: PriorityProfileRules = serde_json::from_str(raw)
        .map_err(|error| ProfileRulesError::new("rules", format!("规则 JSON 不合法: {error}")))?;
    rules.normalized()
}

/// 匹配辅助：`haystack` 已小写，`needle` 允许包含大写字母（防御性兼容）。
pub(crate) fn keyword_hit(haystack_lower: &str, needle: &str) -> bool {
    if needle.bytes().any(|byte| byte.is_ascii_uppercase()) {
        haystack_lower.contains(&needle.to_ascii_lowercase())
    } else {
        haystack_lower.contains(needle)
    }
}

/// 判断候选资源是否满足强类型硬过滤条件。
///
/// - 空过滤条件恒为真（即使缺少 `torrent_info`）。
/// - `include_keywords` 为“任一命中即保留”；`exclude_keywords` 为“任一命中即排除”。
/// - 体积按 1024^3 字节换算为 GB。
/// - 未知分辨率按 `sd` 处理；未知片源不匹配 `video_sources` 白名单。
#[must_use]
pub fn matches_filter(context: &SearchContext, filter: &ResourceFilter) -> bool {
    if filter.is_empty() {
        return true;
    }
    let Some(torrent) = context.torrent_info.as_deref() else {
        return false;
    };
    let meta = context.meta_info.as_deref();
    let raw = classify::raw_text(context);
    let resolution = classify::detect_resolution(meta, &raw).unwrap_or("sd");
    if !filter.resolutions.is_empty() && !filter.resolutions.iter().any(|value| value == resolution)
    {
        return false;
    }
    if filter
        .exclude_resolutions
        .iter()
        .any(|value| value == resolution)
    {
        return false;
    }
    let source = classify::detect_source(meta, &raw);
    if !filter.video_sources.is_empty() {
        let Some(source) = source else {
            return false;
        };
        if !filter.video_sources.iter().any(|value| value == source) {
            return false;
        }
    }
    if let Some(source) = source {
        if filter
            .exclude_video_sources
            .iter()
            .any(|value| value == source)
        {
            return false;
        }
    }
    let hdr = classify::detect_hdr(meta, &raw).unwrap_or("sdr");
    if !filter.hdr_formats.is_empty() && !filter.hdr_formats.iter().any(|value| value == hdr) {
        return false;
    }
    if filter.exclude_hdr_formats.iter().any(|value| value == hdr) {
        return false;
    }
    if filter.free_only
        && !torrent
            .download_factor
            .is_some_and(|value| value.abs() < f64::EPSILON)
    {
        return false;
    }
    if filter.exclude_hr && torrent.hit_and_run {
        return false;
    }
    if let Some(min_seeders) = filter.min_seeders {
        if torrent.seeders < min_seeders {
            return false;
        }
    }
    // 配置了任一体积硬过滤时，缺失/未知体积（size == 0）一律 fail-closed 拒绝。
    if (filter.min_size_gb.is_some() || filter.max_size_gb.is_some()) && torrent.size == 0 {
        return false;
    }
    let size_gb = torrent.size as f64 / BYTES_PER_GB;
    if let Some(min_size_gb) = filter.min_size_gb {
        if size_gb < min_size_gb {
            return false;
        }
    }
    if let Some(max_size_gb) = filter.max_size_gb {
        if size_gb > max_size_gb {
            return false;
        }
    }
    if !filter.include_keywords.is_empty() || !filter.exclude_keywords.is_empty() {
        let haystack = classify::match_text(context);
        if !filter.include_keywords.is_empty()
            && !filter
                .include_keywords
                .iter()
                .any(|keyword| keyword_hit(&haystack, keyword))
        {
            return false;
        }
        if filter
            .exclude_keywords
            .iter()
            .any(|keyword| keyword_hit(&haystack, keyword))
        {
            return false;
        }
    }
    if let Some(site_ids) = filter.site_ids.as_ref().filter(|ids| !ids.is_empty()) {
        let Some(site) = torrent.site else {
            return false;
        };
        if !site_ids.contains(&site) {
            return false;
        }
    }
    true
}

/// 排序维度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSortBy {
    /// 按评分（默认）。
    #[default]
    Score,
    /// 按做种数。
    Seeders,
    /// 按体积。
    Size,
    /// 按发布时间。
    Pubdate,
}

impl SearchSortBy {
    /// 全部取值。
    pub const ALL: [Self; 4] = [Self::Score, Self::Seeders, Self::Size, Self::Pubdate];

    /// 稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Score => "score",
            Self::Seeders => "seeders",
            Self::Size => "size",
            Self::Pubdate => "pubdate",
        }
    }

    /// 解析稳定英文值（大小写不敏感，拒绝其他值）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let lowered = raw.trim().to_ascii_lowercase();
        Self::ALL
            .iter()
            .copied()
            .find(|value| value.as_str() == lowered)
    }
}

/// 排序方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    /// 降序（默认）。
    #[default]
    Desc,
    /// 升序。
    Asc,
}

impl SortOrder {
    /// 全部取值。
    pub const ALL: [Self; 2] = [Self::Desc, Self::Asc];

    /// 稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desc => "desc",
            Self::Asc => "asc",
        }
    }

    /// 解析稳定英文值（大小写不敏感，拒绝其他值）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let lowered = raw.trim().to_ascii_lowercase();
        Self::ALL
            .iter()
            .copied()
            .find(|value| value.as_str() == lowered)
    }
}

/// 排序规范：维度 + 方向（默认 score desc）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchSort {
    /// 排序维度。
    pub sort_by: SearchSortBy,
    /// 排序方向。
    pub sort_order: SortOrder,
}

fn context_seeders(context: &SearchContext) -> u32 {
    context
        .torrent_info
        .as_ref()
        .map_or(0, |torrent| torrent.seeders)
}

fn context_size(context: &SearchContext) -> u64 {
    context
        .torrent_info
        .as_ref()
        .map_or(0, |torrent| torrent.size)
}

fn context_title(context: &SearchContext) -> &str {
    context
        .torrent_info
        .as_ref()
        .and_then(|torrent| torrent.title.as_deref())
        .unwrap_or("")
}

fn parse_pubdate_key(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    if let Some(timestamp) = parse_unix_timestamp(trimmed) {
        return Some(timestamp);
    }
    if let Some(timestamp) = parse_iso8601_timestamp(trimmed) {
        return Some(timestamp);
    }
    parse_rfc2822_timestamp(trimmed)
}

/// Unix 秒 / Unix 毫秒（≥ 10^12 视为毫秒并归一化为秒）。
fn parse_unix_timestamp(raw: &str) -> Option<i64> {
    let (sign, digits) = match raw.as_bytes().first()? {
        b'-' => (-1i64, &raw[1..]),
        b'+' => (1i64, &raw[1..]),
        _ => (1i64, raw),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = sign.checked_mul(digits.parse::<i64>().ok()?)?;
    Some(if value >= 1_000_000_000_000 {
        value / 1_000
    } else {
        value
    })
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant 的 `days_from_civil`：公历日期 → 1970-01-01 起的天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 {
        i64::from(month) - 3
    } else {
        i64::from(month) + 9
    };
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_to_unix(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    offset_seconds: i64,
) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let local = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour).checked_mul(3_600)?)?
        .checked_add(i64::from(minute).checked_mul(60)?)?
        .checked_add(i64::from(second))?;
    local.checked_sub(offset_seconds)
}

fn parse_date_triplet(raw: &str) -> Option<(i64, u32, u32)> {
    let normalized = raw.replace('/', "-");
    let mut parts = normalized.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(0..=9999).contains(&year) {
        return None;
    }
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

/// 解析 `±HH:MM` / `±HHMM` / `±HH` 或 `Z` / `GMT` / `UTC` 偏移（返回相对 UTC 的秒数）。
fn parse_offset_seconds(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("z")
        || trimmed.eq_ignore_ascii_case("utc")
        || trimmed.eq_ignore_ascii_case("gmt")
        || trimmed.eq_ignore_ascii_case("ut")
    {
        return Some(0);
    }
    let sign = match trimmed.as_bytes().first()? {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let rest = &trimmed[1..];
    let (hours, minutes) = if let Some((hours, minutes)) = rest.split_once(':') {
        (hours.parse::<i64>().ok()?, minutes.parse::<i64>().ok()?)
    } else if rest.len() == 4 && rest.is_ascii() {
        (
            rest[..2].parse::<i64>().ok()?,
            rest[2..].parse::<i64>().ok()?,
        )
    } else if rest.len() == 2 {
        (rest.parse::<i64>().ok()?, 0)
    } else {
        return None;
    };
    if hours > 23 || minutes > 59 || hours < 0 || minutes < 0 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

fn parse_iso_time(raw: &str) -> Option<(u32, u32, u32, i64)> {
    let mut time = raw.trim();
    let mut offset = 0i64;
    let bytes = time.as_bytes();
    let has_utc_suffix = bytes.len() >= 3
        && (bytes[bytes.len() - 3..].eq_ignore_ascii_case(b"utc")
            || bytes[bytes.len() - 3..].eq_ignore_ascii_case(b"gmt"));
    if let Some(stripped) = time.strip_suffix('Z').or_else(|| time.strip_suffix('z')) {
        time = stripped;
    } else if has_utc_suffix {
        time = time[..time.len() - 3].trim_end();
    } else if let Some(index) = time.rfind(['+', '-']) {
        let (body, timezone) = time.split_at(index);
        offset = parse_offset_seconds(timezone)?;
        time = body;
    }
    let time = time.split(['.', ',']).next()?;
    let mut parts = time.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = match parts.next() {
        Some(value) => value.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second, offset))
}

/// 解析 RFC 3339 / ISO 8601（含 `Z` / `±HH:MM` / `±HHMM` 与 `YYYY-MM-DD HH:MM:SS`）。
fn parse_iso8601_timestamp(raw: &str) -> Option<i64> {
    let (date_part, time_part) = match raw.find(['T', 't', ' ']) {
        Some(index) => (&raw[..index], Some(&raw[index + 1..])),
        None => (raw, None),
    };
    let (year, month, day) = parse_date_triplet(date_part)?;
    let (hour, minute, second, offset) = match time_part {
        Some(time) => parse_iso_time(time)?,
        None => (0, 0, 0, 0),
    };
    civil_to_unix(year, month, day, hour, minute, second, offset)
}

fn month_from_english(raw: &str) -> Option<u32> {
    let key: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphabetic())
        .take(3)
        .collect::<String>()
        .to_ascii_lowercase();
    match key.as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn is_weekday_token(raw: &str) -> bool {
    let key: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphabetic())
        .take(3)
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        key.as_str(),
        "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun"
    )
}

fn parse_rfc_year(raw: &str) -> Option<i64> {
    if !raw.bytes().all(|byte| byte.is_ascii_digit()) || raw.is_empty() {
        return None;
    }
    let value: i64 = raw.parse().ok()?;
    match raw.len() {
        4 => Some(value),
        2 => Some(if value < 50 {
            2000 + value
        } else {
            1900 + value
        }),
        _ => None,
    }
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let second: u32 = match parts.next() {
        Some(value) => value.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second))
}

/// 解析 RFC 2822 / HTTP 日期（如 `Wed, 31 Jan 2024 00:00:00 GMT`）。
fn parse_rfc2822_timestamp(raw: &str) -> Option<i64> {
    let mut text = raw.trim();
    if let Some(index) = text.find(',') {
        if !is_weekday_token(&text[..index]) {
            return None;
        }
        text = text[index + 1..].trim();
    } else {
        let first = text.split_whitespace().next()?;
        if is_weekday_token(first) {
            text = text[first.len()..].trim_start();
        }
    }
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() < 4 || tokens.len() > 5 {
        return None;
    }
    let day: u32 = tokens[0].parse().ok()?;
    let month = month_from_english(tokens[1])?;
    let year = parse_rfc_year(tokens[2])?;
    let (hour, minute, second) = parse_hms(tokens[3])?;
    let offset = match tokens.get(4) {
        Some(timezone) => parse_offset_seconds(timezone)?,
        None => 0,
    };
    civil_to_unix(year, month, day, hour, minute, second, offset)
}

fn context_pubdate_key(context: &SearchContext) -> Option<i64> {
    context
        .torrent_info
        .as_ref()
        .and_then(|torrent| torrent.pubdate.as_deref())
        .and_then(parse_pubdate_key)
}

fn context_site_id(context: &SearchContext) -> Option<i64> {
    context
        .torrent_info
        .as_ref()
        .and_then(|torrent| torrent.site)
}

fn context_enclosure(context: &SearchContext) -> &str {
    context
        .torrent_info
        .as_ref()
        .and_then(|torrent| torrent.enclosure.as_deref())
        .unwrap_or("")
}

fn context_page_url(context: &SearchContext) -> &str {
    context
        .torrent_info
        .as_ref()
        .and_then(|torrent| torrent.page_url.as_deref())
        .unwrap_or("")
}

/// 发布时间排序：缺失/不可解析的 `pubdate` 在 `asc` 与 `desc` 下都恒排末尾。
fn compare_pubdate(left: &SearchContext, right: &SearchContext, order: SortOrder) -> Ordering {
    match (context_pubdate_key(left), context_pubdate_key(right)) {
        (Some(left_key), Some(right_key)) => {
            let primary = right_key.cmp(&left_key);
            match order {
                SortOrder::Desc => primary,
                SortOrder::Asc => primary.reverse(),
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// 确定性排序比较器：主键按请求维度/方向，次级平局决胜固定为
/// `score desc → seeders desc → title asc → site_id asc → enclosure asc → page_url asc`。
#[must_use]
pub fn compare_contexts(left: &SearchContext, right: &SearchContext, sort: SearchSort) -> Ordering {
    let primary = match sort.sort_by {
        SearchSortBy::Score => {
            let primary = right.score().cmp(&left.score());
            match sort.sort_order {
                SortOrder::Desc => primary,
                SortOrder::Asc => primary.reverse(),
            }
        }
        SearchSortBy::Seeders => {
            let primary = context_seeders(right).cmp(&context_seeders(left));
            match sort.sort_order {
                SortOrder::Desc => primary,
                SortOrder::Asc => primary.reverse(),
            }
        }
        SearchSortBy::Size => {
            let primary = context_size(right).cmp(&context_size(left));
            match sort.sort_order {
                SortOrder::Desc => primary,
                SortOrder::Asc => primary.reverse(),
            }
        }
        SearchSortBy::Pubdate => compare_pubdate(left, right, sort.sort_order),
    };
    primary
        .then_with(|| right.score().cmp(&left.score()))
        .then_with(|| context_seeders(right).cmp(&context_seeders(left)))
        .then_with(|| context_title(left).cmp(context_title(right)))
        .then_with(|| context_site_id(left).cmp(&context_site_id(right)))
        .then_with(|| context_enclosure(left).cmp(context_enclosure(right)))
        .then_with(|| context_page_url(left).cmp(context_page_url(right)))
}

/// 按统一排序规范原地排序。
pub fn sort_results(results: &mut [SearchContext], sort: SearchSort) {
    results.sort_by(|left, right| compare_contexts(left, right, sort));
}

/// 统一二次筛选 + 重新评分 + 重排：绝不修改输入切片（缓存对象保持原样）。
///
/// 生效条件 = 方案硬过滤 AND 本次 ad-hoc 过滤。命中结果被克隆后按方案权重
/// 与自定义规则重新计算 [`ScoreBreakdown`](crate::search::ScoreBreakdown)，
/// 再按 `sort` 排序返回。
#[must_use]
pub fn filter_and_sort(
    results: &[SearchContext],
    profile: Option<&PriorityProfileRules>,
    adhoc: &ResourceFilter,
    sort: SearchSort,
) -> Vec<SearchContext> {
    let mut view = Vec::new();
    for context in results {
        if let Some(rules) = profile {
            if !matches_filter(context, &rules.filter) {
                continue;
            }
        }
        if !matches_filter(context, adhoc) {
            continue;
        }
        let mut cloned = context.clone();
        let breakdown = match profile {
            Some(rules) => crate::search::scorer::score_context_with_rules(&cloned, rules),
            None => crate::search::scorer::score_context(&cloned),
        };
        cloned.score_breakdown = Some(Box::new(breakdown));
        view.push(cloned);
    }
    sort_results(&mut view, sort);
    view
}

#[cfg(test)]
mod tests {
    use omni_meta::{CustomWordRules, MetaInfo};

    use super::*;
    use crate::search::types::{SearchContext, TorrentInfo};

    fn context(title: &str, description: &str) -> SearchContext {
        let meta: MetaInfo =
            omni_meta::recognize_title(title, description, &CustomWordRules::empty());
        SearchContext {
            meta_info: Some(Box::new(meta)),
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                description: Some(description.to_owned()),
                seeders: 10,
                size: 5 * 1024 * 1024 * 1024,
                ..TorrentInfo::default()
            })),
            ..SearchContext::default()
        }
    }

    fn with_torrent(
        mut context: SearchContext,
        edit: impl FnOnce(&mut TorrentInfo),
    ) -> SearchContext {
        if let Some(torrent) = context.torrent_info.as_mut() {
            edit(torrent);
        }
        context
    }

    #[test]
    fn default_weights_match_legacy_scorer_constants() {
        let weights = ScoringWeights::default();
        assert_eq!(weights.resolution_2160, 400);
        assert_eq!(weights.resolution_sd, 100);
        assert_eq!(weights.source_remux, 500);
        assert_eq!(weights.hdr_dolby_vision, 150);
        assert_eq!(weights.language_chinese_subs, 100);
        assert_eq!(weights.promotion_2x_free, 500);
        assert_eq!(weights.health_zero_seeders, -300);
        assert_eq!(weights.health_cap, 400);
        assert_eq!(weights.hit_and_run, -200);
        assert_eq!(weights.site_priority_base, 100);
        assert_eq!(weights.site_priority_step, 20);
        assert_eq!(weights.site_priority_floor, -500);
    }

    #[test]
    fn whitelist_and_bounds_are_enforced() {
        let filter = ResourceFilter {
            resolutions: vec!["2160P".to_owned(), "1080p".to_owned()],
            ..ResourceFilter::default()
        };
        let normalized = filter.normalized().expect("valid");
        assert_eq!(normalized.resolutions, vec!["2160p", "1080p"]);

        let bad = ResourceFilter {
            resolutions: vec!["4k".to_owned()],
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());

        let bad = ResourceFilter {
            video_sources: vec!["web-dl".to_owned()],
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());

        let bad = ResourceFilter {
            hdr_formats: vec!["hdr10".to_owned()],
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());

        let bad = ResourceFilter {
            resolutions: vec!["1080p".to_owned(); 9],
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());

        let bad = ResourceFilter {
            min_size_gb: Some(f64::NAN),
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());
        let bad = ResourceFilter {
            max_size_gb: Some(-1.0),
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());
        let bad = ResourceFilter {
            min_size_gb: Some(20.0),
            max_size_gb: Some(10.0),
            ..ResourceFilter::default()
        };
        assert!(bad.normalized().is_err());
        let ok = ResourceFilter {
            min_size_gb: Some(1.0),
            max_size_gb: Some(10_000.0),
            ..ResourceFilter::default()
        };
        assert!(ok.normalized().is_ok());
    }

    #[test]
    fn keyword_lists_are_literal_case_insensitive_and_bounded() {
        let keywords = parse_keyword_list(" FRDS , 中字,frds ").expect("keywords");
        assert_eq!(keywords, vec!["frds", "中字"]);
        let long = "x".repeat(MAX_KEYWORD_CHARS + 1);
        assert!(parse_keyword_list(&long).is_err());
        let too_many = (0..=MAX_FILTER_KEYWORDS)
            .map(|index| format!("word{index}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_keyword_list(&too_many).is_err());
        // 正则元字符按字面量处理，不产生匹配也不报错。
        let context = context("Show 2024 1080p FRDS x264", "");
        let filter = ResourceFilter {
            include_keywords: vec!["frds".to_owned()],
            ..ResourceFilter::default()
        }
        .normalized()
        .expect("normalized");
        assert!(matches_filter(&context, &filter));
        let regex_like = ResourceFilter {
            include_keywords: vec![".*".to_owned()],
            ..ResourceFilter::default()
        }
        .normalized()
        .expect("literal pattern");
        assert!(!matches_filter(&context, &regex_like));
        let excluded = ResourceFilter {
            exclude_keywords: vec!["x264".to_owned()],
            ..ResourceFilter::default()
        }
        .normalized()
        .expect("normalized");
        assert!(!matches_filter(&context, &excluded));
    }

    #[test]
    fn filters_cover_resolution_source_hdr_free_hr_seeders_size_and_site() {
        let base = context("Show 2024 2160p DV HDR10+ Remux", "中字");
        let filter = |edit: &dyn Fn(&mut ResourceFilter)| {
            let mut filter = ResourceFilter::default();
            edit(&mut filter);
            filter.normalized().expect("normalized")
        };
        assert!(matches_filter(
            &base,
            &filter(&|f| f.resolutions = vec!["2160p".to_owned()])
        ));
        assert!(!matches_filter(
            &base,
            &filter(&|f| f.resolutions = vec!["1080p".to_owned()])
        ));
        assert!(!matches_filter(
            &base,
            &filter(&|f| f.exclude_resolutions = vec!["2160p".to_owned()])
        ));
        assert!(matches_filter(
            &base,
            &filter(&|f| f.video_sources = vec!["remux".to_owned()])
        ));
        assert!(!matches_filter(
            &base,
            &filter(&|f| f.exclude_video_sources = vec!["remux".to_owned()])
        ));
        assert!(matches_filter(
            &base,
            &filter(&|f| f.hdr_formats = vec!["dv".to_owned()])
        ));
        assert!(!matches_filter(
            &base,
            &filter(&|f| f.exclude_hdr_formats = vec!["dv".to_owned()])
        ));
        let sd = context("Show 2024 1080p WEB-DL x264", "");
        assert!(matches_filter(
            &sd,
            &filter(&|f| f.hdr_formats = vec!["sdr".to_owned()])
        ));
        assert!(!matches_filter(
            &sd,
            &filter(&|f| f.exclude_hdr_formats = vec!["sdr".to_owned()])
        ));

        let free = with_torrent(base.clone(), |t| {
            t.download_factor = Some(0.0);
            t.seeders = 30;
            t.size = 8 * 1024 * 1024 * 1024;
            t.site = Some(3);
        });
        assert!(matches_filter(&free, &filter(&|f| f.free_only = true)));
        assert!(!matches_filter(&base, &filter(&|f| f.free_only = true)));
        assert!(matches_filter(
            &free,
            &filter(&|f| f.min_seeders = Some(30))
        ));
        assert!(!matches_filter(
            &free,
            &filter(&|f| f.min_seeders = Some(31))
        ));
        assert!(matches_filter(
            &free,
            &filter(&|f| {
                f.min_size_gb = Some(8.0);
                f.max_size_gb = Some(8.0);
            })
        ));
        assert!(!matches_filter(
            &free,
            &filter(&|f| f.max_size_gb = Some(7.99))
        ));
        assert!(matches_filter(
            &free,
            &filter(&|f| f.site_ids = Some(vec![3]))
        ));
        assert!(!matches_filter(
            &free,
            &filter(&|f| f.site_ids = Some(vec![4]))
        ));
        let hr = with_torrent(base, |t| t.hit_and_run = true);
        assert!(!matches_filter(&hr, &filter(&|f| f.exclude_hr = true)));
        assert!(matches_filter(&hr, &filter(&|f| f.exclude_hr = false)));
    }

    #[test]
    fn custom_rules_adjust_score_and_reasons_and_are_clamped() {
        use crate::search::scorer::score_context_with_rules;

        let context = context("Show 2024 1080p WEB-DL FRDS x264", "");
        let default_score = crate::search::scorer::score_context(&context);
        let rules = PriorityProfileRules {
            custom_rules: vec![
                CustomScoreRule {
                    label: "FRDS".to_owned(),
                    pattern: "frds".to_owned(),
                    delta: 200,
                },
                CustomScoreRule {
                    label: "neg".to_owned(),
                    pattern: "x264".to_owned(),
                    delta: -50,
                },
                CustomScoreRule {
                    label: "miss".to_owned(),
                    pattern: "不存在的词".to_owned(),
                    delta: 999,
                },
            ],
            ..PriorityProfileRules::default()
        }
        .normalized()
        .expect("normalized");
        let scored = score_context_with_rules(&context, &rules);
        assert_eq!(scored.custom, 150);
        assert_eq!(scored.total, default_score.total + 150);
        assert!(
            scored
                .reasons
                .iter()
                .any(|reason| reason == "custom:FRDS=+200")
        );
        assert!(
            scored
                .reasons
                .iter()
                .any(|reason| reason == "custom:neg=-50")
        );
        assert!(!scored.reasons.iter().any(|reason| reason.contains("miss")));
        // 默认规则与旧评分完全一致（custom = 0，reason 数量不变）。
        let baseline = score_context_with_rules(&context, &PriorityProfileRules::default());
        assert_eq!(baseline, default_score);
        assert_eq!(baseline.custom, 0);
        assert_eq!(baseline.reasons.len(), 8);
        // 超出范围的 delta 被钳制。
        let clamped = CustomScoreRule {
            label: "big".to_owned(),
            pattern: "frds".to_owned(),
            delta: 99_999,
        }
        .normalized(0)
        .expect("clamped");
        assert_eq!(clamped.delta, MAX_RULE_DELTA);
    }

    #[test]
    fn custom_rule_limits_are_enforced() {
        let rule = CustomScoreRule {
            label: "l".to_owned(),
            pattern: "p".to_owned(),
            delta: 1,
        };
        let rules = PriorityProfileRules {
            custom_rules: vec![rule; MAX_CUSTOM_RULES + 1],
            ..PriorityProfileRules::default()
        };
        assert!(rules.normalized().is_err());
        let bad = PriorityProfileRules {
            custom_rules: vec![CustomScoreRule {
                label: "x".repeat(MAX_RULE_LABEL_CHARS + 1),
                pattern: "p".to_owned(),
                delta: 1,
            }],
            ..PriorityProfileRules::default()
        };
        assert!(bad.normalized().is_err());
        let bad = PriorityProfileRules {
            custom_rules: vec![CustomScoreRule {
                label: "l".to_owned(),
                pattern: "x".repeat(MAX_RULE_PATTERN_CHARS + 1),
                delta: 1,
            }],
            ..PriorityProfileRules::default()
        };
        assert!(bad.normalized().is_err());
    }

    #[test]
    fn weights_are_clamped_and_saturate() {
        let weights = ScoringWeights {
            resolution_2160: i64::MAX,
            promotion_free: i64::MIN,
            ..ScoringWeights::default()
        }
        .normalized();
        assert_eq!(weights.resolution_2160, MAX_WEIGHT_ABS);
        assert_eq!(weights.promotion_free, -MAX_WEIGHT_ABS);
        let rules = PriorityProfileRules {
            weights: ScoringWeights {
                resolution_2160: 5000,
                source_remux: 5000,
                hdr_dolby_vision: 5000,
                language_chinese_subs: 5000,
                promotion_2x_free: 5000,
                health_cap: 5000,
                site_priority_base: 5000,
                site_priority_step: -5000,
                site_priority_floor: -5000,
                ..ScoringWeights::default()
            },
            ..PriorityProfileRules::default()
        }
        .normalized()
        .expect("normalized");
        let context = with_torrent(
            context("Show 2024 2160p DV HDR10+ Remux 中字", ""),
            |torrent| {
                torrent.upload_factor = Some(2.0);
                torrent.download_factor = Some(0.0);
                torrent.seeders = u32::MAX;
                torrent.site_priority = i64::MAX;
            },
        );
        let score = crate::search::scorer::score_context_with_rules(&context, &rules);
        let expected = score
            .resolution
            .saturating_add(score.source)
            .saturating_add(score.hdr)
            .saturating_add(score.language)
            .saturating_add(score.promotion)
            .saturating_add(score.health)
            .saturating_add(score.site_priority)
            .saturating_add(score.hit_and_run)
            .saturating_add(score.custom);
        assert_eq!(score.total, expected);
        assert!(score.total > 0);
    }

    #[test]
    fn sorting_is_deterministic_with_tie_breakers() {
        let make = |title: &str, score: i64, seeders: u32, size: u64, pubdate: &str| {
            let mut context = context(title, "");
            if let Some(torrent) = context.torrent_info.as_mut() {
                torrent.seeders = seeders;
                torrent.size = size;
                torrent.pubdate = Some(pubdate.to_owned());
            }
            context.score_breakdown = Some(Box::new(crate::search::types::ScoreBreakdown {
                total: score,
                ..crate::search::types::ScoreBreakdown::default()
            }));
            context
        };
        let mut items = vec![
            make("B", 100, 10, 30, "2024-01-02 00:00:00"),
            make("A", 100, 10, 20, "2024-01-03 00:00:00"),
            make("C", 100, 20, 10, "2024-01-01 00:00:00"),
            make("D", 50, 99, 40, "2024-01-04 00:00:00"),
        ];
        let titles = |items: &[SearchContext]| -> Vec<String> {
            items
                .iter()
                .map(|context| {
                    context
                        .torrent_info
                        .as_ref()
                        .and_then(|torrent| torrent.title.clone())
                        .unwrap_or_default()
                })
                .collect()
        };
        sort_results(
            &mut items,
            SearchSort {
                sort_by: SearchSortBy::Score,
                sort_order: SortOrder::Desc,
            },
        );
        assert_eq!(titles(&items), vec!["C", "A", "B", "D"]);

        let mut by_seeders = vec![
            make("B", 100, 10, 30, "2024-01-02 00:00:00"),
            make("A", 100, 10, 20, "2024-01-03 00:00:00"),
            make("C", 50, 20, 10, "2024-01-01 00:00:00"),
        ];
        sort_results(
            &mut by_seeders,
            SearchSort {
                sort_by: SearchSortBy::Seeders,
                sort_order: SortOrder::Desc,
            },
        );
        assert_eq!(titles(&by_seeders), vec!["C", "A", "B"]);

        let mut by_size = vec![
            make("A", 100, 10, 30, "2024-01-02 00:00:00"),
            make("B", 50, 10, 10, "2024-01-03 00:00:00"),
            make("C", 10, 10, 20, "2024-01-01 00:00:00"),
        ];
        sort_results(
            &mut by_size,
            SearchSort {
                sort_by: SearchSortBy::Size,
                sort_order: SortOrder::Asc,
            },
        );
        assert_eq!(titles(&by_size), vec!["B", "C", "A"]);

        let mut by_pubdate = vec![
            make("A", 100, 10, 30, "2024-01-02 00:00:00"),
            make("B", 50, 10, 10, "2024-01-03 12:00:00"),
            make("C", 10, 10, 20, "2024-01-01 00:00:00"),
        ];
        sort_results(
            &mut by_pubdate,
            SearchSort {
                sort_by: SearchSortBy::Pubdate,
                sort_order: SortOrder::Desc,
            },
        );
        assert_eq!(titles(&by_pubdate), vec!["B", "A", "C"]);

        // 相同输入的不同初始顺序得到相同输出（稳定不抖动）。
        let mut reversed = by_size.clone();
        reversed.reverse();
        sort_results(
            &mut reversed,
            SearchSort {
                sort_by: SearchSortBy::Size,
                sort_order: SortOrder::Asc,
            },
        );
        assert_eq!(titles(&reversed), titles(&by_size));
    }

    #[test]
    fn filter_and_sort_does_not_mutate_cache_objects_and_recomputes_profile_score() {
        let a = with_torrent(context("Show 2024 1080p WEB-DL FRDS", ""), |t| {
            t.title = Some("A".to_owned());
            t.size = 3 * 1024 * 1024 * 1024;
            t.seeders = 5;
        });
        let b = with_torrent(context("Show 2024 1080p WEB-DL", ""), |t| {
            t.title = Some("B".to_owned());
            t.size = 1024 * 1024 * 1024;
            t.seeders = 5;
        });
        let cached = vec![a, b];
        let rules = PriorityProfileRules {
            custom_rules: vec![CustomScoreRule {
                label: "FRDS".to_owned(),
                pattern: "frds".to_owned(),
                delta: 2000,
            }],
            ..PriorityProfileRules::default()
        }
        .normalized()
        .expect("normalized");
        let view = filter_and_sort(
            &cached,
            Some(&rules),
            &ResourceFilter::default(),
            SearchSort {
                sort_by: SearchSortBy::Size,
                sort_order: SortOrder::Asc,
            },
        );
        assert_eq!(view.len(), 2);
        assert_eq!(
            view[0]
                .torrent_info
                .as_ref()
                .and_then(|t| t.title.as_deref()),
            Some("B")
        );
        assert_eq!(
            view[1]
                .torrent_info
                .as_ref()
                .and_then(|t| t.title.as_deref()),
            Some("A")
        );
        assert!(view[1].score() > view[0].score());
        // 缓存原始对象评分未被 mutate。
        assert_eq!(cached[0].score(), 0);
        assert_eq!(cached[1].score(), 0);
        // 二次筛选：仅 free_only 时 B 被剔除。
        let only_free = filter_and_sort(
            &cached,
            None,
            &ResourceFilter {
                free_only: true,
                ..ResourceFilter::default()
            }
            .normalized()
            .expect("normalized"),
            SearchSort::default(),
        );
        assert!(only_free.is_empty());
    }

    #[test]
    fn parse_sort_enums_are_strict() {
        assert_eq!(SearchSortBy::parse("score"), Some(SearchSortBy::Score));
        assert_eq!(SearchSortBy::parse("SEEDERS"), Some(SearchSortBy::Seeders));
        assert_eq!(SearchSortBy::parse("size"), Some(SearchSortBy::Size));
        assert_eq!(SearchSortBy::parse("pubdate"), Some(SearchSortBy::Pubdate));
        assert_eq!(SearchSortBy::parse("rating"), None);
        assert_eq!(SortOrder::parse("desc"), Some(SortOrder::Desc));
        assert_eq!(SortOrder::parse("asc"), Some(SortOrder::Asc));
        assert_eq!(SortOrder::parse("up"), None);
    }

    #[test]
    fn profile_rules_serde_roundtrip_and_unknown_fields() {
        let json = r#"{
            "filter": {"resolutions": ["1080p"], "free_only": true, "exclude_hr": true, "max_size_gb": 20.0},
            "weights": {"promotion_free": 900, "promotion_2x_free": 1000},
            "custom_rules": [{"label": "FRDS", "pattern": "FRDS", "delta": 200}]
        }"#;
        let rules: PriorityProfileRules = serde_json::from_str(json).expect("parse");
        let normalized = rules.normalized().expect("normalized");
        assert_eq!(normalized.filter.resolutions, vec!["1080p"]);
        assert_eq!(normalized.weights.promotion_free, 900);
        assert_eq!(normalized.weights.resolution_2160, 400);
        assert_eq!(normalized.custom_rules[0].pattern, "frds");
        assert!(serde_json::from_str::<PriorityProfileRules>(r#"{"bogus":1}"#).is_err());
        assert!(serde_json::from_str::<ResourceFilter>(r#"{"bogus":1}"#).is_err());
        assert!(serde_json::from_str::<ScoringWeights>(r#"{"bogus":1}"#).is_err());
        assert!(serde_json::from_str::<CustomScoreRule>(r#"{"bogus":1}"#).is_err());
        // 缺省字段由默认值补齐。
        let empty: PriorityProfileRules = serde_json::from_str("{}").expect("defaults");
        assert_eq!(empty.weights, ScoringWeights::default());
        assert!(empty.filter.is_empty());
        assert!(empty.custom_rules.is_empty());
    }

    #[test]
    fn csv_lists_reject_empty_oversized_and_too_many_commas() {
        assert!(parse_keyword_list("").is_err());
        assert!(parse_keyword_list(",,,").is_err());
        assert!(parse_keyword_list(" , , ").is_err());
        assert!(parse_resolution_list("").is_err());
        assert!(parse_resolution_list(",,,").is_err());
        assert!(parse_video_source_list("").is_err());
        assert!(parse_hdr_format_list("").is_err());
        assert!(parse_keyword_list(&",".repeat(10_000)).is_err());
        assert!(parse_keyword_list(&"a".repeat(2049)).is_err());
        let many_commas = (0..=65).map(|_| "a").collect::<Vec<_>>().join(",");
        assert!(parse_keyword_list(&many_commas).is_err());
        let too_long = format!("1080p,{}", "x".repeat(2048));
        assert!(parse_resolution_list(&too_long).is_err());
        // 合法输入仍可用。
        assert_eq!(
            parse_resolution_list("2160p, 1080p").expect("ok"),
            vec!["2160p", "1080p"]
        );
        assert_eq!(
            parse_keyword_list("FRDS,中字").expect("ok"),
            vec!["frds", "中字"]
        );
    }

    #[test]
    fn pubdate_parser_supports_rfc3339_rfc2822_and_unix_epochs() {
        let expected = [
            ("Wed, 31 Jan 2024 00:00:00 GMT", 1_706_659_200_i64),
            ("31 Jan 2024 00:00:00 UTC", 1_706_659_200),
            ("Wed, 31 Jan 2024 08:00:00 +0800", 1_706_659_200),
            ("Wed, 31 Jan 2024 00:00:00 -0500", 1_706_677_200),
            ("2024-01-31T00:00:00Z", 1_706_659_200),
            ("2024-01-31T08:00:00+08:00", 1_706_659_200),
            ("2024-01-30T19:00:00-05:00", 1_706_659_200),
            ("2024-01-31 00:00:00", 1_706_659_200),
            ("2024-01-31", 1_706_659_200),
            ("2024-01-31T00:00:00.500Z", 1_706_659_200),
            ("1706659200", 1_706_659_200),
            ("1706659200000", 1_706_659_200),
        ];
        for (raw, timestamp) in expected {
            assert_eq!(parse_pubdate_key(raw), Some(timestamp), "raw={raw}");
        }
        for raw in [
            "",
            "not a date",
            "2024-13-01",
            "2024-02-30",
            "2024-01-31T25:00:00Z",
            "Wed, 32 Jan 2024 00:00:00 GMT",
            "2024-01-31T00:00:00éé",
            "2024-01-01 00:00:00中文",
            "2024-01-01T00:00:00+€a",
            "Wed, 31 Jan 2024 00:00:00 +€a",
        ] {
            assert_eq!(parse_pubdate_key(raw), None, "raw={raw}");
        }
    }

    #[test]
    fn pubdate_sorting_handles_mixed_formats_and_none_always_last() {
        let make = |title: &str, pubdate: Option<&str>| {
            let mut context = context(title, "");
            if let Some(torrent) = context.torrent_info.as_mut() {
                torrent.title = Some(title.to_owned());
                torrent.pubdate = pubdate.map(str::to_owned);
            }
            context
        };
        let mut items = vec![
            make("rfc2822", Some("Wed, 31 Jan 2024 00:00:00 GMT")),
            make("iso_offset", Some("2024-02-01T08:00:00+08:00")),
            make("iso_space", Some("2024-01-30 12:00:00")),
            make("epoch_seconds", Some("1706572800")),
            make("epoch_millis", Some("1706832000000")),
            make("missing", None),
            make("garbage", Some("not a date")),
        ];
        let titles = |items: &[SearchContext]| -> Vec<String> {
            items
                .iter()
                .map(|context| {
                    context
                        .torrent_info
                        .as_ref()
                        .and_then(|torrent| torrent.title.clone())
                        .unwrap_or_default()
                })
                .collect()
        };
        sort_results(
            &mut items,
            SearchSort {
                sort_by: SearchSortBy::Pubdate,
                sort_order: SortOrder::Desc,
            },
        );
        assert_eq!(
            titles(&items),
            vec![
                "epoch_millis",
                "iso_offset",
                "rfc2822",
                "iso_space",
                "epoch_seconds",
                "garbage",
                "missing"
            ]
        );
        sort_results(
            &mut items,
            SearchSort {
                sort_by: SearchSortBy::Pubdate,
                sort_order: SortOrder::Asc,
            },
        );
        assert_eq!(
            titles(&items),
            vec![
                "epoch_seconds",
                "iso_space",
                "rfc2822",
                "iso_offset",
                "epoch_millis",
                "garbage",
                "missing"
            ]
        );
    }

    #[test]
    fn size_zero_is_rejected_by_any_size_filter() {
        let mut context = context("Show 2024 1080p WEB-DL", "");
        if let Some(torrent) = context.torrent_info.as_mut() {
            torrent.size = 0;
        }
        for filter in [
            ResourceFilter {
                max_size_gb: Some(100.0),
                ..ResourceFilter::default()
            },
            ResourceFilter {
                min_size_gb: Some(0.0),
                ..ResourceFilter::default()
            },
            ResourceFilter {
                min_size_gb: Some(0.0),
                max_size_gb: Some(10_000.0),
                ..ResourceFilter::default()
            },
        ] {
            let filter = filter.normalized().expect("normalized");
            assert!(!matches_filter(&context, &filter));
        }
        // 未配置体积条件时 size=0 不因体积被拒。
        assert!(matches_filter(&context, &ResourceFilter::default()));
        // filter_and_sort（搜索视图）同样 fail-closed。
        let view = filter_and_sort(
            &[context],
            None,
            &ResourceFilter {
                max_size_gb: Some(10.0),
                ..ResourceFilter::default()
            }
            .normalized()
            .expect("normalized"),
            SearchSort::default(),
        );
        assert!(view.is_empty());
    }

    #[test]
    fn final_tie_breakers_are_total_and_permutation_invariant() {
        let make = |title: &str, site: Option<i64>, enclosure: &str, page_url: &str| {
            let mut context = context(title, "");
            if let Some(torrent) = context.torrent_info.as_mut() {
                torrent.title = Some(title.to_owned());
                torrent.site = site;
                torrent.enclosure = Some(enclosure.to_owned());
                torrent.page_url = Some(page_url.to_owned());
                torrent.seeders = 10;
                torrent.size = 1024;
            }
            context.score_breakdown = Some(Box::new(crate::search::types::ScoreBreakdown {
                total: 100,
                ..crate::search::types::ScoreBreakdown::default()
            }));
            context
        };
        let items = vec![
            make("same", Some(2), "enc-b", "page-b"),
            make("same", Some(1), "enc-c", "page-c"),
            make("same", Some(1), "enc-a", "page-a"),
            make("same", Some(1), "enc-a", "page-z"),
        ];
        let keys = |items: &[SearchContext]| -> Vec<(Option<i64>, String, String)> {
            items
                .iter()
                .map(|context| {
                    let torrent = context.torrent_info.as_ref().expect("torrent");
                    (
                        torrent.site,
                        torrent.enclosure.clone().unwrap_or_default(),
                        torrent.page_url.clone().unwrap_or_default(),
                    )
                })
                .collect()
        };
        let mut forward = items.clone();
        sort_results(&mut forward, SearchSort::default());
        let expected = keys(&forward);
        assert_eq!(
            expected,
            vec![
                (Some(1), "enc-a".to_owned(), "page-a".to_owned()),
                (Some(1), "enc-a".to_owned(), "page-z".to_owned()),
                (Some(1), "enc-c".to_owned(), "page-c".to_owned()),
                (Some(2), "enc-b".to_owned(), "page-b".to_owned()),
            ]
        );
        let mut reversed = items.clone();
        reversed.reverse();
        sort_results(&mut reversed, SearchSort::default());
        assert_eq!(keys(&reversed), expected);
        let mut rotated = items;
        rotated.rotate_left(2);
        sort_results(&mut rotated, SearchSort::default());
        assert_eq!(keys(&rotated), expected);
    }

    #[test]
    fn non_ascii_pubdates_are_treated_as_missing_and_sorted_last() {
        let invalid_dates = [
            "2024-01-31T00:00:00éé",
            "2024-01-01 00:00:00中文",
            "2024-01-01T00:00:00+€a",
            "Wed, 31 Jan 2024 00:00:00 +€a",
        ];
        let mut items = Vec::new();
        for (index, raw) in invalid_dates.iter().enumerate() {
            assert_eq!(parse_pubdate_key(raw), None);
            let mut context = context(&format!("bad-{index}"), "");
            if let Some(torrent) = context.torrent_info.as_mut() {
                torrent.title = Some(format!("bad-{index}"));
                torrent.pubdate = Some((*raw).to_owned());
            }
            items.push(context);
        }
        let mut valid = context("valid", "");
        if let Some(torrent) = valid.torrent_info.as_mut() {
            torrent.title = Some("valid".to_owned());
            torrent.pubdate = Some("2024-02-01T00:00:00Z".to_owned());
        }
        items.push(valid);
        let titles = |items: &[SearchContext]| -> Vec<String> {
            items
                .iter()
                .map(|context| {
                    context
                        .torrent_info
                        .as_ref()
                        .and_then(|torrent| torrent.title.clone())
                        .unwrap_or_default()
                })
                .collect()
        };
        for order in [SortOrder::Desc, SortOrder::Asc] {
            let mut sorted = items.clone();
            sort_results(
                &mut sorted,
                SearchSort {
                    sort_by: SearchSortBy::Pubdate,
                    sort_order: order,
                },
            );
            let ordered = titles(&sorted);
            assert_eq!(ordered[0], "valid", "order={order:?} -> {ordered:?}");
            let tail = &ordered[1..];
            assert!(
                tail.iter().all(|title| title.starts_with("bad-")),
                "non-ascii pubdates must sort last in {order:?}: {ordered:?}"
            );
        }
    }
}
