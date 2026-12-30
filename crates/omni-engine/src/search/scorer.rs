//! 确定性资源评分。
//!
//! 评分只依赖 [`SearchContext`] 的 `meta_info` 与 `torrent_info` 字段（以及
//! 种子标题/描述等原始文本回退），不使用随机数或当前时间；同一输入永远得到
//! 相同结果。各分量独立计分并记录到 [`ScoreBreakdown::reasons`]。
//!
//! [`score_context`] 使用内置默认权重（与历史行为完全一致）；需要可调权重
//! 与自定义加减分时使用 [`score_context_with_rules`]。所有维度计算均使用
//! 饱和算术，绝不整数溢出；属性识别复用 [`crate::search::classify`] 的
//! O(n) 线性实现，不使用任何正则。

use crate::search::classify;
use crate::search::profile::{CustomScoreRule, PriorityProfileRules, ScoringWeights};
use crate::search::types::{ScoreBreakdown, SearchContext};

/// 对一条搜索结果做确定性评分（内置默认权重，等价 `PriorityProfileRules::default()`）。
///
/// 读取 `meta_info` 的结构化字段（分辨率、片源、HDR、语言、Web 来源），
/// 并以种子标题/描述与 `meta_info` 的文本字段作为回退；`torrent_info` 的
/// 促销倍率、做种数、优先级与 H&R 标记直接参与计分。没有 `torrent_info`
/// 时返回全零明细。
#[must_use]
pub fn score_context(context: &SearchContext) -> ScoreBreakdown {
    score_context_with_weights(context, &ScoringWeights::default(), &[])
}

/// 使用一套优先级方案（权重 + 自定义加减分规则）评分。
#[must_use]
pub fn score_context_with_rules(
    context: &SearchContext,
    rules: &PriorityProfileRules,
) -> ScoreBreakdown {
    score_context_with_weights(context, &rules.weights, &rules.custom_rules)
}

/// 使用显式权重与自定义规则评分（所有加减法饱和处理）。
#[must_use]
pub fn score_context_with_weights(
    context: &SearchContext,
    weights: &ScoringWeights,
    custom_rules: &[CustomScoreRule],
) -> ScoreBreakdown {
    let Some(torrent) = context.torrent_info.as_deref() else {
        return ScoreBreakdown::default();
    };
    let meta = context.meta_info.as_deref();
    let raw = classify::raw_text(context);

    let (resolution, resolution_label) = resolution_score(meta, &raw, weights);
    let (source, source_label) = source_score(meta, &raw, weights);
    let (hdr, hdr_label) = hdr_score(meta, &raw, weights);
    let (language, language_label) = language_score(weights, &raw);
    let (promotion, promotion_label) = promotion_score(context, weights);
    let health = health_score(torrent.seeders, weights);
    let priority = site_priority(torrent.site_priority, weights);
    let hit_and_run = if torrent.hit_and_run {
        weights.hit_and_run
    } else {
        0
    };

    let mut custom = 0i64;
    let mut reasons = vec![
        format!("resolution:{resolution_label}={resolution:+}"),
        format!("source:{source_label}={source:+}"),
        format!("hdr:{hdr_label}={hdr:+}"),
        format!("language:{language_label}={language:+}"),
        format!("promotion:{promotion_label}={promotion:+}"),
        format!("health:seeders={}={health:+}", torrent.seeders),
        format!("site_priority:pri={}={priority:+}", torrent.site_priority),
        format!("hit_and_run:{}={hit_and_run:+}", torrent.hit_and_run),
    ];
    if !custom_rules.is_empty() {
        let haystack = classify::match_text(context);
        for rule in custom_rules {
            if crate::search::profile::keyword_hit(&haystack, &rule.pattern) {
                custom = custom.saturating_add(rule.delta);
                reasons.push(format!("custom:{}={:+}", rule.label, rule.delta));
            }
        }
    }

    let total = resolution
        .saturating_add(source)
        .saturating_add(hdr)
        .saturating_add(language)
        .saturating_add(promotion)
        .saturating_add(health)
        .saturating_add(priority)
        .saturating_add(hit_and_run)
        .saturating_add(custom);

    ScoreBreakdown {
        resolution,
        source,
        hdr,
        language,
        promotion,
        health,
        site_priority: priority,
        hit_and_run,
        custom,
        total,
        reasons,
    }
}

/// 站点优先级得分：数值越小得分越高，并做上下界截断。
fn site_priority(pri: i64, weights: &ScoringWeights) -> i64 {
    let floor = weights.site_priority_floor.min(weights.site_priority_base);
    weights
        .site_priority_base
        .saturating_sub(pri.saturating_mul(weights.site_priority_step))
        .clamp(floor, weights.site_priority_base)
}

/// 健康度得分：`log2(seeders + 1)` 平滑加成，0 做种重罚。
fn health_score(seeders: u32, weights: &ScoringWeights) -> i64 {
    if seeders == 0 {
        return weights.health_zero_seeders;
    }
    let bonus = ((f64::from(seeders) + 1.0).log2() * 50.0).round() as i64;
    bonus.min(weights.health_cap)
}

fn resolution_score(
    meta: Option<&omni_meta::MetaInfo>,
    raw: &str,
    weights: &ScoringWeights,
) -> (i64, &'static str) {
    match classify::detect_resolution(meta, raw) {
        Some("2160p") => (weights.resolution_2160, "2160p"),
        Some("1080p") => (weights.resolution_1080, "1080p"),
        Some("720p") => (weights.resolution_720, "720p"),
        Some("sd") => (weights.resolution_sd, "sd"),
        _ => (weights.resolution_sd, "unknown"),
    }
}

fn source_score(
    meta: Option<&omni_meta::MetaInfo>,
    raw: &str,
    weights: &ScoringWeights,
) -> (i64, &'static str) {
    match classify::detect_source(meta, raw) {
        Some("remux") => (weights.source_remux, "remux"),
        Some("bluray") => (weights.source_bluray, "bluray"),
        Some("web_dl") => (weights.source_web_dl, "web-dl"),
        Some("webrip") => (weights.source_webrip, "webrip"),
        Some("hdtv") => (weights.source_hdtv, "hdtv"),
        _ => (0, "unknown"),
    }
}

fn hdr_score(
    meta: Option<&omni_meta::MetaInfo>,
    raw: &str,
    weights: &ScoringWeights,
) -> (i64, &'static str) {
    match classify::detect_hdr(meta, raw) {
        Some("dv") => (weights.hdr_dolby_vision, "dolby_vision"),
        Some("hdr10+") => (weights.hdr10_plus, "hdr10+"),
        Some("hdr") => (weights.hdr_base, "hdr"),
        _ => (0, "none"),
    }
}

fn language_score(weights: &ScoringWeights, raw: &str) -> (i64, &'static str) {
    let mut score = 0i64;
    let mut labels: Vec<&'static str> = Vec::new();
    if raw.contains("中字")
        || raw.contains("中文字幕")
        || raw.contains("简中")
        || raw.contains("繁中")
        || raw.contains("中英")
    {
        score = score.saturating_add(weights.language_chinese_subs);
        labels.push("中字");
    }
    if raw.contains("国语") || raw.contains("国配") || raw.contains("普通话") {
        score = score.saturating_add(weights.language_mandarin);
        labels.push("国语");
    }
    if raw.contains("粤语") || raw.contains("粤配") || raw.contains("广东话") {
        score = score.saturating_add(weights.language_cantonese);
        labels.push("粤语");
    }
    if labels.is_empty() {
        (0, "none")
    } else {
        // 固定顺序：中字、国语、粤语。
        let label = match labels.as_slice() {
            ["中字"] => "中字",
            ["国语"] => "国语",
            ["粤语"] => "粤语",
            ["中字", "国语"] => "中字+国语",
            ["中字", "粤语"] => "中字+粤语",
            ["国语", "粤语"] => "国语+粤语",
            _ => "中字+国语+粤语",
        };
        (score, label)
    }
}

fn promotion_score(context: &SearchContext, weights: &ScoringWeights) -> (i64, &'static str) {
    let torrent = context.torrent_info.as_ref();
    let upload = torrent.and_then(|t| t.upload_factor);
    let download = torrent.and_then(|t| t.download_factor);
    let is_zero_download = download.is_some_and(|value| value.abs() < f64::EPSILON);
    let is_two_x_upload = upload.is_some_and(|value| value >= 2.0 - f64::EPSILON);

    // 促销只读取结构化倍率字段（upload_factor / download_factor），
    // 绝不扫描标题/描述里的裸 `free` / `50%`。
    if is_zero_download && is_two_x_upload {
        return (weights.promotion_2x_free, "2xfree");
    }
    if is_zero_download {
        return (weights.promotion_free, "free");
    }
    if download.is_some_and(|value| (value - 0.5).abs() < 1e-6) {
        return (weights.promotion_50, "50%");
    }
    if download.is_some_and(|value| (value - 0.3).abs() < 1e-6) {
        return (weights.promotion_30, "30%");
    }
    (0, "normal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::types::{SearchContext, TorrentInfo};
    use omni_meta::{CustomWordRules, MetaInfo};

    fn context(title: &str, description: &str, seeders: u32, pri: i64) -> SearchContext {
        let meta: MetaInfo =
            omni_meta::recognize_title(title, description, &CustomWordRules::empty());
        SearchContext {
            meta_info: Some(Box::new(meta)),
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                description: Some(description.to_owned()),
                seeders,
                peers: 0,
                grabs: 0,
                site_priority: pri,
                size: 1024,
                ..TorrentInfo::default()
            })),
            ..SearchContext::default()
        }
    }

    fn with_factors(
        mut context: SearchContext,
        upload_factor: Option<f64>,
        download_factor: Option<f64>,
    ) -> SearchContext {
        if let Some(torrent) = context.torrent_info.as_mut() {
            torrent.upload_factor = upload_factor;
            torrent.download_factor = download_factor;
        }
        context
    }

    #[test]
    fn score_is_deterministic() {
        let context = with_factors(
            context("Show 2024 2160p DV HDR10+ Remux 中字 国语", "", 42, 0),
            Some(2.0),
            Some(0.0),
        );
        let first = score_context(&context);
        let second = score_context(&context);
        assert_eq!(first, second);
        assert_eq!(
            first.total,
            first.resolution
                + first.source
                + first.hdr
                + first.language
                + first.promotion
                + first.health
                + first.site_priority
                + first.hit_and_run
                + first.custom
        );
        assert_eq!(first.reasons.len(), 8);
    }

    #[test]
    fn ranking_prefers_quality_promotion_and_health() {
        let best = with_factors(
            context("Show 2024 2160p DV HDR10+ Remux 中字 国语", "", 100, 0),
            Some(2.0),
            Some(0.0),
        );
        let mid = context("Show 2024 1080p WEB-DL H264 中字", "", 10, 1);
        let worst = context("Show 2024 720p HDTV H264", "", 0, 3);
        let best_score = score_context(&best).total;
        let mid_score = score_context(&mid).total;
        let worst_score = score_context(&worst).total;
        assert!(best_score > mid_score, "{best_score} > {mid_score}");
        assert!(mid_score > worst_score, "{mid_score} > {worst_score}");
    }

    #[test]
    fn component_values_are_explicit() {
        let weights = ScoringWeights::default();
        let context = with_factors(
            context("Show 2024 2160p Remux DV 中字", "", 31, 0),
            Some(2.0),
            Some(0.0),
        );
        let score = score_context(&context);
        assert_eq!(score.resolution, weights.resolution_2160);
        assert_eq!(score.source, weights.source_remux);
        assert_eq!(score.hdr, weights.hdr_dolby_vision);
        assert_eq!(score.language, weights.language_chinese_subs);
        assert_eq!(score.promotion, weights.promotion_2x_free);
        assert_eq!(score.health, 250);
        assert_eq!(score.site_priority, weights.site_priority_base);
        assert_eq!(score.hit_and_run, 0);
        assert_eq!(score.custom, 0);
    }

    #[test]
    fn raw_title_and_description_are_used_as_fallback() {
        let mut context = context("Show 2024 1080p WEB-DL", "国语 50%", 5, 0);
        if let Some(meta) = context.meta_info.as_mut() {
            meta.resource_pix.clear();
            meta.resource_type.clear();
        }
        // 促销不再扫描描述里的 `50%`，必须来自结构化倍率字段。
        assert_eq!(score_context(&context).promotion, 0);
        context = with_factors(context, None, Some(0.5));
        let score = score_context(&context);
        assert_eq!(score.resolution, ScoringWeights::default().resolution_1080);
        assert_eq!(score.source, ScoringWeights::default().source_web_dl);
        assert_eq!(score.language, ScoringWeights::default().language_mandarin);
        assert_eq!(score.promotion, ScoringWeights::default().promotion_50);
    }

    #[test]
    fn promotion_ignores_title_and_description_and_uses_structured_fields() {
        let free_guy = context("Free Guy 2021 1080p WEB-DL", "Free 50% 免费", 20, 0);
        let score = score_context(&free_guy);
        assert_eq!(
            score.promotion, 0,
            "title/description must not trigger free"
        );
        assert!(
            score
                .reasons
                .iter()
                .any(|reason| reason == "promotion:normal=+0")
        );

        let mut structured = free_guy.clone();
        if let Some(torrent) = structured.torrent_info.as_mut() {
            torrent.download_factor = Some(0.0);
        }
        assert_eq!(
            score_context(&structured).promotion,
            ScoringWeights::default().promotion_free
        );

        let mut two_x = structured.clone();
        if let Some(torrent) = two_x.torrent_info.as_mut() {
            torrent.upload_factor = Some(2.0);
        }
        assert_eq!(
            score_context(&two_x).promotion,
            ScoringWeights::default().promotion_2x_free
        );
    }

    #[test]
    fn promotion_levels_are_ordered() {
        let weights = ScoringWeights::default();
        let base = context("Show 2024 1080p WEB-DL", "", 20, 0);
        let scores: Vec<i64> = [
            (Some(2.0), Some(0.0)),
            (Some(1.0), Some(0.0)),
            (None, Some(0.5)),
            (None, Some(0.3)),
            (None, None),
        ]
        .into_iter()
        .map(|(upload, download)| {
            score_context(&with_factors(base.clone(), upload, download)).promotion
        })
        .collect();
        assert_eq!(
            scores,
            vec![
                weights.promotion_2x_free,
                weights.promotion_free,
                weights.promotion_50,
                weights.promotion_30,
                0
            ]
        );
    }

    #[test]
    fn dvdrip_and_hddvd_are_not_dolby_vision() {
        let dvdrip = context("Show 2024 DVDRip 1080p", "", 20, 0);
        let hddvd = context("Show 2024 HDDVD 1080p", "", 20, 0);
        let hdrip = context("Show 2024 HDRip 1080p", "", 20, 0);
        assert_eq!(score_context(&dvdrip).hdr, 0);
        assert_eq!(score_context(&hddvd).hdr, 0);
        assert_eq!(score_context(&hdrip).hdr, 0);
        let dolby = context("Show 2024 2160p Dolby Vision 中字", "", 20, 0);
        assert_eq!(
            score_context(&dolby).hdr,
            ScoringWeights::default().hdr_dolby_vision
        );
    }

    #[test]
    fn hit_and_run_and_zero_seeders_are_penalized() {
        let weights = ScoringWeights::default();
        let mut plain = context("Show 2024 1080p WEB-DL", "", 20, 0);
        let healthy = score_context(&plain);
        if let Some(torrent) = plain.torrent_info.as_mut() {
            torrent.hit_and_run = true;
            torrent.seeders = 0;
        }
        let penalized = score_context(&plain);
        assert_eq!(penalized.hit_and_run, weights.hit_and_run);
        assert_eq!(penalized.health, weights.health_zero_seeders);
        assert!(penalized.total < healthy.total);
        let zero = health_score(0, &weights);
        assert_eq!(zero, weights.health_zero_seeders);
        assert!(health_score(1, &weights) > zero);
        assert!(health_score(3, &weights) > health_score(1, &weights));
        assert!(health_score(1024, &weights) <= weights.health_cap);
    }

    #[test]
    fn lower_priority_number_scores_higher() {
        let first = score_context(&context("Show 2024 1080p WEB-DL", "", 20, 0));
        let second = score_context(&context("Show 2024 1080p WEB-DL", "", 20, 1));
        assert!(first.site_priority > second.site_priority);
        assert!(first.total > second.total);
        assert!(
            first
                .reasons
                .iter()
                .any(|reason| reason.starts_with("site_priority:"))
        );
    }

    #[test]
    fn no_torrent_info_scores_zero() {
        let score = score_context(&SearchContext::default());
        assert_eq!(score.total, 0);
        assert!(score.reasons.is_empty());
    }

    #[test]
    fn weighted_rules_change_component_values_and_reasons() {
        let mut rules = PriorityProfileRules::default();
        rules.weights.promotion_free = 900;
        rules.weights.promotion_2x_free = 1000;
        let free = with_factors(
            context("Show 2024 1080p WEB-DL", "", 20, 0),
            Some(1.0),
            Some(0.0),
        );
        let score = score_context_with_rules(&free, &rules);
        assert_eq!(score.promotion, 900);
        let two_x = with_factors(
            context("Show 2024 1080p WEB-DL", "", 20, 0),
            Some(2.0),
            Some(0.0),
        );
        assert_eq!(score_context_with_rules(&two_x, &rules).promotion, 1000);
        let normal = context("Show 2024 1080p WEB-DL", "", 20, 0);
        assert_eq!(score_context_with_rules(&normal, &rules).promotion, 0);
    }
}
