//! Path recognition: combine filename, parent title/year/season and media ids.

use std::sync::LazyLock;

use regex::Regex;

use crate::model::{MetaInfo, Tracer};
use crate::title::parse_title_internal;

fn rx(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("invalid static regex {pattern:?}: {error}"),
    }
}

static RE_TMDB_LIST: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        rx(r"(?i)\[tmdbid[=\-](\d+)\]"),
        rx(r"(?i)\[tmdb[=\-](\d+)\]"),
        rx(r"(?i)\{tmdbid[=\-](\d+)\}"),
        rx(r"(?i)\{tmdb[=\-](\d+)\}"),
        rx(r"(?i)\(tmdbid[=\-]\s*(\d+)\s*\)"),
        rx(r"(?i)\(tmdb[=\-]\s*(\d+)\s*\)"),
    ]
});
static RE_BANGUMI_LIST: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        rx(r"(?i)\[bangumiid[=\-](\d+)\]"),
        rx(r"(?i)\[bangumi[=\-](\d+)\]"),
        rx(r"(?i)\{bangumiid[=\-](\d+)\}"),
        rx(r"(?i)\{bangumi[=\-](\d+)\}"),
    ]
});
static RE_ANILIST_LIST: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        rx(r"(?i)\[anilistid[=\-](\d+)\]"),
        rx(r"(?i)\[anilist[=\-](\d+)\]"),
        rx(r"(?i)\{anilistid[=\-](\d+)\}"),
        rx(r"(?i)\{anilist[=\-](\d+)\}"),
    ]
});
static RE_SEASON_DIR: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)^(?:(?:Season\s*|S)(\d{1,3})|第\s*([0-9一二三四五六七八九十]+)\s*[季期])(?:\s*\(\d{4}\))?$",
    )
});

static RE_EXPLICIT_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)第\s*[0-9一二三四五六七八九十]+\s*[季期]|\bSeason\s*\d{1,3}\b|(?:^|[^A-Za-z0-9])S\d{1,2}(?:[^A-Za-z0-9]|$)",
    )
});

const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "ape", "wav", "m4a", "aac", "ogg", "opus", "wma", "dts", "dsf", "dff", "aiff",
    "alac", "mka",
];

const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "mp4", "avi", "mov", "wmv", "flv", "ts", "m2ts", "m4v", "webm", "rmvb", "rm",
    "iso", "mpg", "mpeg", "vob", "3gp", "f4v", "asf", "mts", "divx", "ogm", "ass", "srt", "ssa",
    "sub", "idx", "sup", "vtt", "smi", "mka",
];

fn extension(segment: &str) -> Option<&str> {
    let index = segment.rfind('.')?;
    let suffix = &segment[index + 1..];
    let lower = suffix.to_ascii_lowercase();
    if MEDIA_EXTENSIONS.contains(&lower.as_str()) || AUDIO_EXTENSIONS.contains(&lower.as_str()) {
        Some(suffix)
    } else {
        None
    }
}

fn season_from_dir(segment: &str) -> Option<i64> {
    let caps = RE_SEASON_DIR.captures(segment.trim())?;
    if let Some(group) = caps.get(1) {
        return group.as_str().parse::<i64>().ok();
    }
    caps.get(2).and_then(|group| cn_number(group.as_str()))
}

fn cn_number(text: &str) -> Option<i64> {
    if let Ok(value) = text.parse::<i64>() {
        return Some(value);
    }
    let digits = [
        ('零', 0i64),
        ('一', 1),
        ('二', 2),
        ('三', 3),
        ('四', 4),
        ('五', 5),
        ('六', 6),
        ('七', 7),
        ('八', 8),
        ('九', 9),
    ];
    let chars = text.chars().collect::<Vec<_>>();
    if let Some(position) = chars.iter().position(|ch| *ch == '十') {
        let tens = if position == 0 {
            1
        } else {
            digits
                .iter()
                .find(|(ch, _)| *ch == chars[position - 1])
                .map(|(_, value)| *value)?
        };
        let ones = if position + 1 < chars.len() {
            digits
                .iter()
                .find(|(ch, _)| *ch == chars[position + 1])
                .map(|(_, value)| *value)?
        } else {
            0
        };
        return Some(tens * 10 + ones);
    }
    if chars.len() == 1 {
        return digits
            .iter()
            .find(|(ch, _)| *ch == chars[0])
            .map(|(_, value)| *value);
    }
    None
}

fn is_season_dir(segment: &str) -> bool {
    RE_SEASON_DIR.is_match(segment.trim())
}

fn extract_media_id(path: &str) -> (Option<String>, Option<String>) {
    for (source, list) in [
        ("themoviedb", &*RE_TMDB_LIST),
        ("bangumi", &*RE_BANGUMI_LIST),
        ("anilist", &*RE_ANILIST_LIST),
    ] {
        for regex in list.iter() {
            if let Some(caps) = regex.captures(path) {
                if let Some(group) = caps.get(1) {
                    let id = group.as_str();
                    if id != "0" && !id.is_empty() {
                        return (Some(source.to_string()), Some(id.to_string()));
                    }
                    return (None, None);
                }
            }
        }
    }
    (None, None)
}

fn is_subtitle_like(stem: &str) -> bool {
    [
        "字幕", "双语", "雙語", "特效", "中字", "简体", "繁体", "简英", "简繁", "内封", "中英",
        "国配", "国语", "雙語",
    ]
    .iter()
    .any(|keyword| stem.contains(keyword))
}

fn copy_name(from: &MetaInfo, to: &mut MetaInfo) {
    to.cn_name = from.cn_name.clone();
    to.en_name = from.en_name.clone();
    to.name = from.name.clone();
}

/// Parse a path into metadata.
pub(crate) fn parse_path_internal(path: &str, tracer: &mut Tracer) -> MetaInfo {
    let normalized = path.trim().replace('\\', "/");
    let trailing_slash = normalized.ends_with('/');
    let components = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if components.is_empty() {
        return MetaInfo {
            media_type: "未知".to_string(),
            title: path.to_string(),
            ..MetaInfo::default()
        };
    }
    let last = components[components.len() - 1];
    let ext = extension(last).map(str::to_string);
    let is_audio = ext
        .as_deref()
        .is_some_and(|value| AUDIO_EXTENSIONS.contains(&value.to_ascii_lowercase().as_str()));
    let directory = trailing_slash || is_season_dir(last) || ext.is_none();

    // Determine the title directory, optional season directory and optional file stem.
    let mut season_dir: Option<&str> = None;
    let mut title_dir: Option<&str> = None;
    let mut file_stem: Option<String> = None;

    if directory {
        if is_season_dir(last) {
            season_dir = Some(last);
            if components.len() >= 2 {
                title_dir = Some(components[components.len() - 2]);
            }
        } else {
            title_dir = Some(last);
        }
    } else {
        let stem = match &ext {
            Some(suffix) => &last[..last.len() - suffix.len() - 1],
            None => last,
        };
        file_stem = Some(stem.to_string());
        if components.len() >= 2 {
            let parent = components[components.len() - 2];
            if is_season_dir(parent) {
                season_dir = Some(parent);
                if components.len() >= 3 {
                    title_dir = Some(components[components.len() - 3]);
                }
            } else {
                title_dir = Some(parent);
            }
        }
    }

    if is_audio {
        let mut meta = MetaInfo {
            media_type: "音乐".to_string(),
            ..MetaInfo::default()
        };
        let stem = file_stem.clone().unwrap_or_else(|| last.to_string());
        let song = stem
            .rsplit(" - ")
            .next()
            .unwrap_or(&stem)
            .trim()
            .to_string();
        meta.title = song.clone();
        meta.name = song.clone();
        meta.original_name = song.clone();
        meta.title = path.to_string();
        meta.media_type = "音乐".to_string();
        meta.confidence = 0.8;
        return meta;
    }

    let mut meta = if let Some(stem) = file_stem.as_deref() {
        parse_title_internal(stem, "", true, tracer)
    } else {
        MetaInfo::default()
    };
    let mut dir_meta = match title_dir {
        Some(dir) => parse_title_internal(dir, "", false, tracer),
        None => MetaInfo::default(),
    };
    // The directory is never a filename: drop the media type it inferred only
    // from bare numbers; keep its season/year/name signals.
    if let Some(season) = season_dir.and_then(season_from_dir) {
        dir_meta.begin_season = Some(season);
        dir_meta.end_season = None;
    }

    let file_is_subtitle = file_stem.as_deref().is_some_and(is_subtitle_like);
    if file_stem.is_none() {
        meta = dir_meta.clone();
        if let Some(season) = season_dir.and_then(season_from_dir) {
            meta.begin_season = Some(season);
            meta.end_season = None;
        }
        meta.media_type = if meta.begin_season.is_some() || meta.begin_episode.is_some() {
            "电视剧".to_string()
        } else if meta.media_type.is_empty() || meta.media_type == "未知" {
            "未知".to_string()
        } else {
            meta.media_type.clone()
        };
    } else {
        // Name merging.
        let file_has_name = !meta.cn_name.is_empty() || !meta.en_name.is_empty();
        if file_is_subtitle {
            if !dir_meta.en_name.is_empty() {
                copy_name(&dir_meta, &mut meta);
            } else if !dir_meta.cn_name.is_empty() {
                let stem = file_stem.as_deref().unwrap_or("");
                meta.cn_name = format!("{} {}", dir_meta.cn_name, stem).trim().to_string();
                meta.en_name = String::new();
                meta.name = meta.cn_name.clone();
            }
        } else if !file_has_name {
            copy_name(&dir_meta, &mut meta);
        }

        // Season preference: file > season directory > title directory.
        let dir_explicit_season = title_dir.is_some_and(|dir| RE_EXPLICIT_SEASON.is_match(dir));
        if meta.begin_season.is_none() {
            if let Some(season) = season_dir.and_then(season_from_dir) {
                meta.begin_season = Some(season);
                meta.end_season = None;
            } else if dir_explicit_season {
                meta.begin_season = dir_meta.begin_season;
                meta.end_season = dir_meta.end_season;
            }
        }
        // Year: file first, then parent title directory.
        if meta.year.is_empty() {
            meta.year = dir_meta.year.clone();
        }
        // Tags and streaming source fall back to the parent directory.
        if meta.resource_type.is_empty() {
            meta.resource_type = dir_meta.resource_type.clone();
        }
        if meta.resource_effect.is_empty() {
            meta.resource_effect = dir_meta.resource_effect.clone();
        }
        if meta.resource_pix.is_empty() {
            meta.resource_pix = dir_meta.resource_pix.clone();
        }
        if meta.video_encode.is_empty() {
            meta.video_encode = dir_meta.video_encode.clone();
        }
        if meta.audio_encode.is_empty() {
            meta.audio_encode = dir_meta.audio_encode.clone();
        }
        if meta.web_source.is_empty() {
            meta.web_source = dir_meta.web_source.clone();
        }
        if meta.resource_team.is_empty() {
            meta.resource_team = dir_meta.resource_team.clone();
        }
        if meta.media_type != "电视剧"
            && (meta.begin_season.is_some() || meta.begin_episode.is_some())
        {
            meta.media_type = "电视剧".to_string();
        }
        if meta.name.is_empty() {
            meta.name = if !meta.cn_name.is_empty()
                && meta
                    .cn_name
                    .chars()
                    .all(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
            {
                meta.cn_name.clone()
            } else if !meta.en_name.is_empty() {
                meta.en_name.clone()
            } else {
                meta.cn_name.clone()
            };
        }
        meta.original_name = meta.name.clone();
    }

    if meta.is_anime || dir_meta.is_anime {
        meta.is_anime = true;
    }
    let (source, id) = extract_media_id(&normalized);
    meta.media_source = source;
    meta.media_id = id;
    meta.title = path.to_string();
    if meta.media_type.is_empty() {
        meta.media_type = "未知".to_string();
    }
    meta.confidence = if meta.name.is_empty() { 0.4 } else { 0.95 };
    meta
}

#[cfg(test)]
mod static_pattern_tests {
    use super::*;

    #[test]
    fn all_static_regexes_compile() {
        let _ = &*RE_TMDB_LIST;
        let _ = &*RE_BANGUMI_LIST;
        let _ = &*RE_ANILIST_LIST;
        let _ = &*RE_SEASON_DIR;
        let _ = &*RE_EXPLICIT_SEASON;
    }
}
