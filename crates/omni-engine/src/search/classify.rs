//! 资源属性线性识别（分辨率 / 片源 / HDR / 文本匹配源）。
//!
//! 全部匹配均为 O(n) 线性扫描（大小写不敏感字面量 + ASCII 词边界），
//! 不使用任何正则，天然不存在 ReDoS 风险；评分与结构化过滤共用同一套
//! 识别结果，避免两处规则漂移。

use crate::search::types::SearchContext;

/// 判断字节是否为 ASCII 字母或数字（词边界定义）。
fn is_ascii_alnum(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}

/// 大小写不敏感的字面量整词匹配：`needle` 必须以 ASCII 词边界开始和结束。
///
/// `haystack` 必须已小写；`needle` 为小写 ASCII 字面量。
pub(crate) fn contains_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while start <= haystack.len() {
        let Some(offset) = haystack[start..].find(needle) else {
            return false;
        };
        let position = start + offset;
        let end = position + needle.len();
        let before_ok = position == 0 || !is_ascii_alnum(bytes[position - 1]);
        let after_ok = end >= bytes.len() || !is_ascii_alnum(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        let next = haystack[position..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start = position + next;
    }
    false
}

fn contains_any_token(haystack: &str, needles: &[&str]) -> bool {
    needles
        .iter()
        .any(|needle| contains_token(haystack, needle))
}

/// 线性检测 `hdr10+` / `hdr10 plus`（等价旧静态正则 `hdr10\s*(?:\+|plus)`）。
fn contains_hdr10_plus(text: &str) -> bool {
    let mut start = 0usize;
    while start <= text.len() {
        let Some(offset) = text[start..].find("hdr10") else {
            return false;
        };
        let position = start + offset;
        let mut index = position + 5;
        while let Some(ch) = text[index..].chars().next() {
            if ch.is_whitespace() {
                index += ch.len_utf8();
            } else {
                break;
            }
        }
        let tail = &text[index..];
        if tail.starts_with('+') || tail.starts_with("plus") {
            return true;
        }
        let next = text[position..].chars().next().map_or(1, char::len_utf8);
        start = position + next;
    }
    false
}

/// 把 `meta_info` 文本字段与种子标题/描述拼接成小写文本，作为回退匹配源。
///
/// 与旧版评分器保持完全一致（不加入制作组/编码等字段，避免改变既有识别结果）。
pub(crate) fn raw_text(context: &SearchContext) -> String {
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

/// 关键词/自定义规则匹配源：标题、描述、制作组与全部识别文本字段（小写）。
pub(crate) fn match_text(context: &SearchContext) -> String {
    let mut text = String::new();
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
            meta.video_encode.as_str(),
            meta.audio_encode.as_str(),
            meta.resource_team.as_str(),
            meta.web_source.as_str(),
            meta.year.as_str(),
            meta.season.as_str(),
            meta.episode.as_str(),
            meta.season_episode.as_str(),
        ] {
            if !part.is_empty() {
                text.push_str(&part.to_lowercase());
                text.push(' ');
            }
        }
    }
    if let Some(torrent) = context.torrent_info.as_ref() {
        for part in [
            torrent.title.as_deref().unwrap_or(""),
            torrent.description.as_deref().unwrap_or(""),
        ] {
            if !part.is_empty() {
                text.push_str(&part.to_lowercase());
                text.push(' ');
            }
        }
        for label in &torrent.labels {
            text.push_str(&label.to_lowercase());
            text.push(' ');
        }
    }
    text
}

/// 识别分辨率规范值：`2160p` / `1080p` / `720p` / `sd`。
///
/// 返回 `None` 表示未识别（评分按 SD 处理，过滤按 `sd` 处理）。
pub(crate) fn detect_resolution(
    meta: Option<&omni_meta::MetaInfo>,
    raw: &str,
) -> Option<&'static str> {
    let pix = meta
        .map(|m| m.resource_pix.to_lowercase())
        .unwrap_or_default();
    if !pix.is_empty() {
        if pix.contains("2160") || pix.contains("4k") {
            return Some("2160p");
        }
        if pix.contains("1080") {
            return Some("1080p");
        }
        if pix.contains("720") {
            return Some("720p");
        }
        if pix.contains("480") || pix.contains("576") || pix.contains("sd") {
            return Some("sd");
        }
    }
    if contains_any_token(raw, &["2160p", "2160", "4k"]) {
        Some("2160p")
    } else if contains_any_token(raw, &["1080p", "1080i", "1080"]) {
        Some("1080p")
    } else if contains_any_token(raw, &["720p", "720"]) {
        Some("720p")
    } else if contains_any_token(raw, &["480p", "576p", "sd"]) {
        Some("sd")
    } else {
        None
    }
}

/// 识别片源规范值：`remux` / `bluray` / `web_dl` / `webrip` / `hdtv`。
pub(crate) fn detect_source(meta: Option<&omni_meta::MetaInfo>, raw: &str) -> Option<&'static str> {
    // 原始标题显式含 remux token 时优先归类为 remux，即使元信息标为 BluRay。
    if contains_token(raw, "remux") {
        return Some("remux");
    }
    let declared = meta
        .map(|m| m.resource_type.to_lowercase())
        .unwrap_or_default();
    for (needle, value) in [
        ("remux", "remux"),
        ("bluray", "bluray"),
        ("blu-ray", "bluray"),
        ("bdrip", "bluray"),
        ("brrip", "bluray"),
        ("web-dl", "web_dl"),
        ("webdl", "web_dl"),
        ("web dl", "web_dl"),
        ("webrip", "webrip"),
        ("web-rip", "webrip"),
        ("hdtv", "hdtv"),
    ] {
        if declared.contains(needle) {
            return Some(value);
        }
    }
    if contains_token(raw, "remux") {
        return Some("remux");
    }
    if contains_any_token(
        raw,
        &[
            "bluray", "blu ray", "blu.ray", "blu_ray", "blu-ray", "bdrip", "brrip",
        ],
    ) {
        return Some("bluray");
    }
    if contains_any_token(raw, &["webdl", "web dl", "web.dl", "web_dl", "web-dl"]) {
        return Some("web_dl");
    }
    if contains_any_token(raw, &["webrip", "web rip", "web.rip", "web_rip", "web-rip"]) {
        return Some("webrip");
    }
    if contains_token(raw, "hdtv") {
        return Some("hdtv");
    }
    if meta.is_some_and(|m| !m.web_source.trim().is_empty()) {
        return Some("web_dl");
    }
    None
}

fn has_dolby_vision_token(text: &str) -> bool {
    contains_any_token(
        text,
        &[
            "dolby vision",
            "dolbyvision",
            "dolby.vision",
            "dolby_vision",
            "dolby-vision",
            "dovi",
            "dv",
        ],
    )
}

fn has_hdr_token(text: &str) -> bool {
    contains_any_token(
        text,
        &[
            "hdr",
            "hdr10",
            "hdr vivid",
            "hdr.vivid",
            "hdr_vivid",
            "hdr-vivid",
            "hdrvivid",
        ],
    )
}

/// 识别 HDR 规范值：`dv` / `hdr10+` / `hdr`；返回 `None` 表示 `sdr`。
///
/// 采用互斥优先级（DV > HDR10+ > HDR），与评分器旧行为保持一致。
pub(crate) fn detect_hdr(meta: Option<&omni_meta::MetaInfo>, raw: &str) -> Option<&'static str> {
    let effect = meta
        .map(|m| m.resource_effect.to_lowercase())
        .unwrap_or_default();
    let declared = meta
        .map(|m| format!("{} {}", m.resource_effect, m.resource_type).to_lowercase())
        .unwrap_or_default();
    if effect.contains("dolby vision")
        || effect.contains("dolbyvision")
        || effect.contains("dovi")
        || has_dolby_vision_token(&effect)
        || has_dolby_vision_token(raw)
    {
        return Some("dv");
    }
    if contains_hdr10_plus(&declared) || contains_hdr10_plus(raw) {
        return Some("hdr10+");
    }
    if has_hdr_token(&declared) || has_hdr_token(raw) {
        return Some("hdr");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::types::SearchContext;

    #[test]
    fn token_boundaries_do_not_false_positive() {
        assert!(contains_token("show 2024 2160p web-dl", "2160p"));
        assert!(!contains_token("show 2024 2160px", "2160p"));
        assert!(!contains_token("show 2024 12160p", "2160p"));
        assert!(contains_token("show 2024 4k", "4k"));
        assert!(!contains_token("show 2024 4kits", "4k"));
        assert!(contains_token("movie blu.ray x264", "blu.ray"));
    }

    #[test]
    fn hdr_detection_matches_legacy_semantics() {
        let meta = |effect: &str, kind: &str| omni_meta::MetaInfo {
            resource_effect: effect.to_owned(),
            resource_type: kind.to_owned(),
            ..omni_meta::MetaInfo::default()
        };
        assert_eq!(detect_hdr(Some(&meta("DoVi", "")), ""), Some("dv"));
        assert_eq!(detect_hdr(Some(&meta("Dolby Vision", "")), ""), Some("dv"));
        assert_eq!(detect_hdr(None, "show hdr10+ remux"), Some("hdr10+"));
        assert_eq!(detect_hdr(None, "show hdr10 plus"), Some("hdr10+"));
        assert_eq!(detect_hdr(None, "show hdr vivid"), Some("hdr"));
        assert_eq!(detect_hdr(None, "show dv dvdrip"), Some("dv"));
        assert_eq!(detect_hdr(None, "show dvdrip 1080p"), None);
        assert_eq!(detect_hdr(None, "show hddvd 1080p"), None);
        assert_eq!(detect_hdr(None, "show hdrip 1080p"), None);
    }

    #[test]
    fn resolution_and_source_detection() {
        assert_eq!(detect_resolution(None, "show 2160p remux"), Some("2160p"));
        assert_eq!(detect_resolution(None, "show 1080p web-dl"), Some("1080p"));
        assert_eq!(detect_resolution(None, "show 720p hdtv"), Some("720p"));
        assert_eq!(detect_resolution(None, "show 480p"), Some("sd"));
        assert_eq!(detect_resolution(None, "show x264"), None);
        assert_eq!(detect_source(None, "show remux"), Some("remux"));
        assert_eq!(detect_source(None, "show blu-ray"), Some("bluray"));
        assert_eq!(detect_source(None, "show web dl"), Some("web_dl"));
        assert_eq!(detect_source(None, "show webrip"), Some("webrip"));
        assert_eq!(detect_source(None, "show hdtv"), Some("hdtv"));
        assert_eq!(detect_source(None, "show x264"), None);
    }

    #[test]
    fn match_text_includes_release_group_and_ignores_unused_type() {
        let context = SearchContext {
            torrent_info: Some(Box::new(crate::search::types::TorrentInfo {
                title: Some("Show 2024 1080p".to_owned()),
                description: Some("A Release".to_owned()),
                ..crate::search::types::TorrentInfo::default()
            })),
            meta_info: Some(Box::new(omni_meta::MetaInfo {
                resource_team: "FRDS".to_owned(),
                ..omni_meta::MetaInfo::default()
            })),
            ..SearchContext::default()
        };
        let text = match_text(&context);
        assert!(text.contains("frds"));
        assert!(text.contains("a release"));
        assert!(text.contains("show 2024 1080p"));
    }

    #[test]
    fn raw_remux_token_overrides_declared_bluray() {
        let meta = omni_meta::MetaInfo {
            resource_type: "BluRay".to_owned(),
            ..omni_meta::MetaInfo::default()
        };
        assert_eq!(
            detect_source(Some(&meta), "show 2024 1080p remux x264"),
            Some("remux")
        );
        assert_eq!(
            detect_source(Some(&meta), "show 2024 1080p bluray x264"),
            Some("bluray")
        );
    }
}
