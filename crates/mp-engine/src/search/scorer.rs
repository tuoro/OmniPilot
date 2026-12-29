//! 确定性资源评分。
//!
//! 评分只依赖 [`SearchContext`] 的 `meta_info` 与 `torrent_info` 字段（以及
//! 种子标题/描述等原始文本回退），不使用随机数或当前时间；同一输入永远得到
//! 相同结果。各分量独立计分并记录到 [`ScoreBreakdown::reasons`]。

use std::sync::LazyLock;

use regex::Regex;

use crate::search::types::{ScoreBreakdown, SearchContext};

/// 2160p/4K 分辨率得分。
const RESOLUTION_2160: i64 = 400;
/// 1080p 分辨率得分。
const RESOLUTION_1080: i64 = 300;
/// 720p 分辨率得分。
const RESOLUTION_720: i64 = 200;
/// SD（480p/576p/未知）分辨率得分。
const RESOLUTION_SD: i64 = 100;

/// Remux 片源得分。
const SOURCE_REMUX: i64 = 500;
/// BluRay 片源得分。
const SOURCE_BLURAY: i64 = 400;
/// WEB-DL 片源得分。
const SOURCE_WEB_DL: i64 = 300;
/// WEBRip 片源得分。
const SOURCE_WEBRIP: i64 = 200;
/// HDTV 片源得分。
const SOURCE_HDTV: i64 = 100;

/// Dolby Vision 得分。
const HDR_DOLBY_VISION: i64 = 150;
/// HDR10+ 得分。
const HDR10_PLUS: i64 = 120;
/// HDR10/HDR 得分。
const HDR_BASE: i64 = 100;

/// 中文字幕得分。
const LANGUAGE_CHINESE_SUBS: i64 = 100;
/// 国语（普通话）音轨得分。
const LANGUAGE_MANDARIN: i64 = 60;
/// 粤语音轨得分。
const LANGUAGE_CANTONESE: i64 = 40;

/// 2xFree 促销得分。
const PROMOTION_2X_FREE: i64 = 500;
/// Free 促销得分。
const PROMOTION_FREE: i64 = 400;
/// 50% 促销得分。
const PROMOTION_50: i64 = 300;
/// 30% 促销得分。
const PROMOTION_30: i64 = 200;

/// 零做种惩罚。
const HEALTH_ZERO_SEEDERS: i64 = -300;
/// 健康度加成上限。
const HEALTH_CAP: i64 = 400;

/// H&R 惩罚。
const HIT_AND_RUN_PENALTY: i64 = -200;

/// 站点优先级基准分（`pri == 0` 时取得）。
const SITE_PRIORITY_BASE: i64 = 100;
/// 站点优先级每级扣分。
const SITE_PRIORITY_STEP: i64 = 20;
/// 站点优先级得分下限。
const SITE_PRIORITY_FLOOR: i64 = -500;

static RE_RES_2160: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:2160p|2160|4k)(?:$|[^a-z0-9])").expect("static regex")
});
static RE_RES_1080: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:1080p|1080i|1080)(?:$|[^a-z0-9])").expect("static regex")
});
static RE_RES_720: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:720p|720)(?:$|[^a-z0-9])").expect("static regex")
});
static RE_RES_SD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:480p|576p|sd)(?:$|[^a-z0-9])").expect("static regex")
});

static RE_SOURCE_REMUX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])remux(?:$|[^a-z0-9])").expect("static regex"));
static RE_SOURCE_BLURAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:blu[\s._-]?ray|bdrip|brrip)(?:$|[^a-z0-9])")
        .expect("static regex")
});
static RE_SOURCE_WEB_DL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])web[\s._-]?dl(?:$|[^a-z0-9])").expect("static regex")
});
static RE_SOURCE_WEBRIP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])web[\s._-]?rip(?:$|[^a-z0-9])").expect("static regex")
});
static RE_SOURCE_HDTV: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])hdtv(?:$|[^a-z0-9])").expect("static regex"));

static RE_HDR_DV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])(?:dolby[\s._-]?vision|dovi|dv)(?:$|[^a-z0-9])")
        .expect("static regex")
});
static RE_HDR10_PLUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)hdr10\s*(?:\+|plus)").expect("static regex"));
static RE_HDR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])hdr(?:10|[\s._-]?vivid)?(?:$|[^a-z0-9])").expect("static regex")
});

/// 对一条搜索结果做确定性评分。
///
/// 读取 `meta_info` 的结构化字段（分辨率、片源、HDR、语言、Web 来源），
/// 并以种子标题/描述与 `meta_info` 的文本字段作为回退；`torrent_info` 的
/// 促销倍率、做种数、优先级与 H&R 标记直接参与计分。没有 `torrent_info`
/// 时返回全零明细。
#[must_use]
pub fn score_context(context: &SearchContext) -> ScoreBreakdown {
    let Some(torrent) = context.torrent_info.as_deref() else {
        return ScoreBreakdown::default();
    };
    let meta = context.meta_info.as_deref();
    let raw = raw_text(context);

    let (resolution, resolution_label) = resolution_score(meta, &raw);
    let (source, source_label) = source_score(meta, &raw);
    let (hdr, hdr_label) = hdr_score(meta, &raw);
    let (language, language_label) = language_score(meta, &raw);
    let (promotion, promotion_label) = promotion_score(context);
    let health = health_score(torrent.seeders);
    let priority = site_priority(torrent.pri_order, torrent.site_order);
    let hit_and_run = if torrent.hit_and_run {
        HIT_AND_RUN_PENALTY
    } else {
        0
    };

    let total = resolution + source + hdr + language + promotion + health + priority + hit_and_run;
    let reasons = vec![
        format!("resolution:{resolution_label}={resolution:+}"),
        format!("source:{source_label}={source:+}"),
        format!("hdr:{hdr_label}={hdr:+}"),
        format!("language:{language_label}={language:+}"),
        format!("promotion:{promotion_label}={promotion:+}"),
        format!("health:seeders={}={health:+}", torrent.seeders),
        format!(
            "site_priority:pri={}={priority:+}",
            effective_priority(torrent.pri_order, torrent.site_order)
        ),
        format!("hit_and_run:{}={hit_and_run:+}", torrent.hit_and_run),
    ];

    ScoreBreakdown {
        resolution,
        source,
        hdr,
        language,
        promotion,
        health,
        site_priority: priority,
        hit_and_run,
        total,
        reasons,
    }
}

/// 实际生效的站点优先级：`pri_order` 非零时优先，否则回退 `site_order`。
fn effective_priority(pri_order: i64, site_order: i64) -> i64 {
    if pri_order != 0 {
        pri_order
    } else {
        site_order
    }
}

/// 站点优先级得分：数值越小得分越高，并做上下界截断。
fn site_priority(pri_order: i64, site_order: i64) -> i64 {
    let pri = effective_priority(pri_order, site_order);
    SITE_PRIORITY_BASE
        .saturating_sub(pri.saturating_mul(SITE_PRIORITY_STEP))
        .clamp(SITE_PRIORITY_FLOOR, SITE_PRIORITY_BASE)
}

/// 健康度得分：`log2(seeders + 1)` 平滑加成，0 做种重罚。
fn health_score(seeders: u32) -> i64 {
    if seeders == 0 {
        return HEALTH_ZERO_SEEDERS;
    }
    let bonus = ((f64::from(seeders) + 1.0).log2() * 50.0).round() as i64;
    bonus.min(HEALTH_CAP)
}

/// 把 `meta_info` 文本字段与种子标题/描述拼接成小写文本，作为回退匹配源。
fn raw_text(context: &SearchContext) -> String {
    let mut raw = String::new();
    if let Some(meta) = context.meta_info.as_ref() {
        for part in [
            meta.title.as_str(),
            meta.subtitle.as_str(),
            meta.name.as_str(),
            meta.cn_name.as_str(),
            meta.en_name.as_str(),
            meta.resource_type.as_str(),
            meta.resource_effect.as_str(),
            meta.resource_pix.as_str(),
            meta.web_source.as_str(),
            meta.restype.as_str(),
        ] {
            if !part.is_empty() {
                raw.push_str(&part.to_lowercase());
                raw.push(' ');
            }
        }
    }
    if let Some(torrent) = context.torrent_info.as_ref() {
        for part in [
            torrent.title.as_deref().unwrap_or(""),
            torrent.description.as_deref().unwrap_or(""),
            torrent.volume_factor.as_deref().unwrap_or(""),
        ] {
            if !part.is_empty() {
                raw.push_str(&part.to_lowercase());
                raw.push(' ');
            }
        }
        for label in &torrent.labels {
            raw.push_str(&label.to_lowercase());
            raw.push(' ');
        }
    }
    raw
}

fn resolution_score(meta: Option<&mp_meta::MetaInfo>, raw: &str) -> (i64, &'static str) {
    let pix = meta
        .map(|m| m.resource_pix.to_lowercase())
        .unwrap_or_default();
    if !pix.is_empty() {
        if pix.contains("2160") || pix.contains("4k") {
            return (RESOLUTION_2160, "2160p");
        }
        if pix.contains("1080") {
            return (RESOLUTION_1080, "1080p");
        }
        if pix.contains("720") {
            return (RESOLUTION_720, "720p");
        }
        if pix.contains("480") || pix.contains("576") || pix.contains("sd") {
            return (RESOLUTION_SD, "sd");
        }
    }
    if RE_RES_2160.is_match(raw) {
        (RESOLUTION_2160, "2160p")
    } else if RE_RES_1080.is_match(raw) {
        (RESOLUTION_1080, "1080p")
    } else if RE_RES_720.is_match(raw) {
        (RESOLUTION_720, "720p")
    } else if RE_RES_SD.is_match(raw) {
        (RESOLUTION_SD, "sd")
    } else {
        (RESOLUTION_SD, "unknown")
    }
}

fn source_score(meta: Option<&mp_meta::MetaInfo>, raw: &str) -> (i64, &'static str) {
    let declared = meta
        .map(|m| format!("{} {}", m.resource_type, m.restype).to_lowercase())
        .unwrap_or_default();
    for (needle, score, label) in [
        ("remux", SOURCE_REMUX, "remux"),
        ("bluray", SOURCE_BLURAY, "bluray"),
        ("blu-ray", SOURCE_BLURAY, "bluray"),
        ("bdrip", SOURCE_BLURAY, "bluray"),
        ("brrip", SOURCE_BLURAY, "bluray"),
        ("web-dl", SOURCE_WEB_DL, "web-dl"),
        ("webdl", SOURCE_WEB_DL, "web-dl"),
        ("web dl", SOURCE_WEB_DL, "web-dl"),
        ("webrip", SOURCE_WEBRIP, "webrip"),
        ("web-rip", SOURCE_WEBRIP, "webrip"),
        ("hdtv", SOURCE_HDTV, "hdtv"),
    ] {
        if declared.contains(needle) {
            return (score, label);
        }
    }
    if RE_SOURCE_REMUX.is_match(raw) {
        return (SOURCE_REMUX, "remux");
    }
    if RE_SOURCE_BLURAY.is_match(raw) {
        return (SOURCE_BLURAY, "bluray");
    }
    if RE_SOURCE_WEB_DL.is_match(raw) {
        return (SOURCE_WEB_DL, "web-dl");
    }
    if RE_SOURCE_WEBRIP.is_match(raw) {
        return (SOURCE_WEBRIP, "webrip");
    }
    if RE_SOURCE_HDTV.is_match(raw) {
        return (SOURCE_HDTV, "hdtv");
    }
    if meta.is_some_and(|m| !m.web_source.trim().is_empty()) {
        return (SOURCE_WEB_DL, "web-dl");
    }
    (0, "unknown")
}

fn hdr_score(meta: Option<&mp_meta::MetaInfo>, raw: &str) -> (i64, &'static str) {
    let effect = meta
        .map(|m| m.resource_effect.to_lowercase())
        .unwrap_or_default();
    let declared = meta
        .map(|m| format!("{} {}", m.resource_effect, m.restype).to_lowercase())
        .unwrap_or_default();
    // Dolby Vision 只认结构化 resource_effect，或完整词边界匹配（RE_HDR_DV）；
    // 绝不对 restype/title 做裸 `contains("dv")`（否则 DVDRip / HDDVD 误判）。
    if effect.contains("dolby vision")
        || effect.contains("dolbyvision")
        || effect.contains("dovi")
        || RE_HDR_DV.is_match(&effect)
        || RE_HDR_DV.is_match(raw)
    {
        return (HDR_DOLBY_VISION, "dolby_vision");
    }
    if RE_HDR10_PLUS.is_match(&declared) || RE_HDR10_PLUS.is_match(raw) {
        return (HDR10_PLUS, "hdr10+");
    }
    if RE_HDR.is_match(&declared) || RE_HDR.is_match(raw) {
        return (HDR_BASE, "hdr");
    }
    (0, "none")
}

fn language_score(_meta: Option<&mp_meta::MetaInfo>, raw: &str) -> (i64, &'static str) {
    let mut score = 0;
    let mut labels: Vec<&'static str> = Vec::new();
    if raw.contains("中字")
        || raw.contains("中文字幕")
        || raw.contains("简中")
        || raw.contains("繁中")
        || raw.contains("中英")
    {
        score += LANGUAGE_CHINESE_SUBS;
        labels.push("中字");
    }
    if raw.contains("国语") || raw.contains("国配") || raw.contains("普通话") {
        score += LANGUAGE_MANDARIN;
        labels.push("国语");
    }
    if raw.contains("粤语") || raw.contains("粤配") || raw.contains("广东话") {
        score += LANGUAGE_CANTONESE;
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

fn promotion_score(context: &SearchContext) -> (i64, &'static str) {
    let torrent = context.torrent_info.as_ref();
    let volume_factor = torrent
        .and_then(|t| t.volume_factor.as_deref())
        .unwrap_or("")
        .to_lowercase();
    let upload = torrent.and_then(|t| t.uploadvolumefactor);
    let download = torrent.and_then(|t| t.downloadvolumefactor);
    let is_zero_download = download.is_some_and(|value| value.abs() < f64::EPSILON);
    let is_two_x_upload = upload.is_some_and(|value| value >= 2.0 - f64::EPSILON);

    // 促销只读取结构化字段（volume_factor / uploadvolumefactor /
    // downloadvolumefactor），绝不扫描标题/描述里的裸 `free` / `50%`。
    if volume_factor.contains("2xfree")
        || volume_factor.contains("2x free")
        || volume_factor.contains("2x免费")
        || (is_zero_download && is_two_x_upload)
    {
        return (PROMOTION_2X_FREE, "2xfree");
    }
    if volume_factor.contains("free") || volume_factor.contains("免费") || is_zero_download {
        return (PROMOTION_FREE, "free");
    }
    if volume_factor.contains("50%") || download.is_some_and(|value| (value - 0.5).abs() < 1e-6) {
        return (PROMOTION_50, "50%");
    }
    if volume_factor.contains("30%") || download.is_some_and(|value| (value - 0.3).abs() < 1e-6) {
        return (PROMOTION_30, "30%");
    }
    (0, "normal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::types::{SearchContext, TorrentInfo};
    use mp_meta::{CustomWordRules, MetaInfo};

    fn context(title: &str, description: &str, seeders: u32, pri: i64) -> SearchContext {
        let meta: MetaInfo =
            mp_meta::recognize_title(title, description, &CustomWordRules::empty());
        SearchContext {
            meta_info: Some(Box::new(meta)),
            torrent_info: Some(Box::new(TorrentInfo {
                title: Some(title.to_owned()),
                description: Some(description.to_owned()),
                seeders,
                peers: 0,
                grabs: 0,
                pri_order: pri,
                site_order: pri,
                size: 1024,
                ..TorrentInfo::default()
            })),
            ..SearchContext::default()
        }
    }

    fn with_promotion(mut context: SearchContext, volume_factor: &str) -> SearchContext {
        if let Some(torrent) = context.torrent_info.as_mut() {
            torrent.volume_factor = Some(volume_factor.to_owned());
        }
        context
    }

    #[test]
    fn score_is_deterministic() {
        let context = with_promotion(
            context("Show 2024 2160p DV HDR10+ Remux 中字 国语", "", 42, 0),
            "2xFree",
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
        );
        assert_eq!(first.reasons.len(), 8);
    }

    #[test]
    fn ranking_prefers_quality_promotion_and_health() {
        let best = with_promotion(
            context("Show 2024 2160p DV HDR10+ Remux 中字 国语", "", 100, 0),
            "2xFree",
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
        let context = with_promotion(
            context("Show 2024 2160p Remux DV 中字", "", 31, 0),
            "2xFree",
        );
        let score = score_context(&context);
        assert_eq!(score.resolution, RESOLUTION_2160);
        assert_eq!(score.source, SOURCE_REMUX);
        assert_eq!(score.hdr, HDR_DOLBY_VISION);
        assert_eq!(score.language, LANGUAGE_CHINESE_SUBS);
        assert_eq!(score.promotion, PROMOTION_2X_FREE);
        assert_eq!(score.health, 250);
        assert_eq!(score.site_priority, SITE_PRIORITY_BASE);
        assert_eq!(score.hit_and_run, 0);
    }

    #[test]
    fn raw_title_and_description_are_used_as_fallback() {
        let mut context = context("Show 2024 1080p WEB-DL", "国语 50%", 5, 0);
        if let Some(meta) = context.meta_info.as_mut() {
            meta.resource_pix.clear();
            meta.resource_type.clear();
            meta.restype.clear();
        }
        // 促销不再扫描描述里的 `50%`，必须来自结构化 volume_factor。
        assert_eq!(score_context(&context).promotion, 0);
        context = with_promotion(context, "50%");
        let score = score_context(&context);
        assert_eq!(score.resolution, RESOLUTION_1080);
        assert_eq!(score.source, SOURCE_WEB_DL);
        assert_eq!(score.language, LANGUAGE_MANDARIN);
        assert_eq!(score.promotion, PROMOTION_50);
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
            torrent.downloadvolumefactor = Some(0.0);
        }
        assert_eq!(score_context(&structured).promotion, PROMOTION_FREE);

        let mut two_x = structured.clone();
        if let Some(torrent) = two_x.torrent_info.as_mut() {
            torrent.uploadvolumefactor = Some(2.0);
        }
        assert_eq!(score_context(&two_x).promotion, PROMOTION_2X_FREE);
    }

    #[test]
    fn promotion_levels_are_ordered() {
        let base = context("Show 2024 1080p WEB-DL", "", 20, 0);
        let scores: Vec<i64> = ["2xFree", "Free", "50%", "30%", ""]
            .into_iter()
            .map(|factor| score_context(&with_promotion(base.clone(), factor)).promotion)
            .collect();
        assert_eq!(
            scores,
            vec![
                PROMOTION_2X_FREE,
                PROMOTION_FREE,
                PROMOTION_50,
                PROMOTION_30,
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
        assert_eq!(score_context(&dolby).hdr, HDR_DOLBY_VISION);
    }

    #[test]
    fn hit_and_run_and_zero_seeders_are_penalized() {
        let mut plain = context("Show 2024 1080p WEB-DL", "", 20, 0);
        let healthy = score_context(&plain);
        if let Some(torrent) = plain.torrent_info.as_mut() {
            torrent.hit_and_run = true;
            torrent.seeders = 0;
        }
        let penalized = score_context(&plain);
        assert_eq!(penalized.hit_and_run, HIT_AND_RUN_PENALTY);
        assert_eq!(penalized.health, HEALTH_ZERO_SEEDERS);
        assert!(penalized.total < healthy.total);
        let zero = health_score(0);
        assert_eq!(zero, HEALTH_ZERO_SEEDERS);
        assert!(health_score(1) > zero);
        assert!(health_score(3) > health_score(1));
        assert!(health_score(1024) <= HEALTH_CAP);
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
}
