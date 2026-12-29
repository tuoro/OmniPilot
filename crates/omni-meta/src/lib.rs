//! OmniPilot 媒体元数据识别引擎。
//!
//! Phase 2 zero-backtracking recognition engine for movies, TV series and
//! anime titles. Public entry points:
//!
//! * [`recognize_title`] / [`recognize_title_with_trace`]
//! * [`recognize_path`] / [`recognize_path_with_trace`]
//! * [`CustomWordRules`] for legacy-compatible custom words
//! * [`MetaInfo`] / [`RecognitionTrace`] result types
//!
//! All regular expressions are compiled once into `LazyLock` statics and the
//! `regex` crate guarantees linear-time matching. Multi-keyword tag scanning is
//! a single Aho-Corasick pass.

mod model;
mod path;
mod rules;
mod tags;
mod title;

use std::sync::LazyLock;

use regex::Regex;

pub use model::{MAX_LIST_ENTRIES, MetaInfo, RecognitionTrace, TraceEntry};
pub use rules::CustomWordRules;

use model::Tracer;

fn rx(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("invalid static regex {pattern:?}: {error}"),
    }
}

static RE_TRACE_YEAR: LazyLock<Regex> = LazyLock::new(|| rx(r"^\d{4}$"));

fn add_result_trace(tracer: &mut Tracer, meta: &MetaInfo) {
    if !tracer.is_enabled() {
        return;
    }
    if !meta.name.is_empty() {
        tracer.add("name", &meta.name, "name", meta.confidence);
    }
    if !meta.cn_name.is_empty() {
        tracer.add("title_split", &meta.cn_name, "cn_name", 0.9);
    }
    if !meta.en_name.is_empty() {
        tracer.add("title_split", &meta.en_name, "en_name", 0.9);
    }
    if RE_TRACE_YEAR.is_match(&meta.year) {
        tracer.add("year", &meta.year, "year", 0.9);
    }
    if let Some(season) = meta.begin_season {
        tracer.add("season", &season.to_string(), "begin_season", 0.9);
    }
    if let Some(episode) = meta.begin_episode {
        tracer.add("episode", &episode.to_string(), "begin_episode", 0.9);
    }
    for (rule, token, field) in [
        ("resource_type", &meta.resource_type, "resource_type"),
        ("resource_effect", &meta.resource_effect, "resource_effect"),
        ("resolution", &meta.resource_pix, "resource_pix"),
        ("video_codec", &meta.video_encode, "video_encode"),
        ("audio_codec", &meta.audio_encode, "audio_encode"),
        ("web_source", &meta.web_source, "web_source"),
        ("resource_team", &meta.resource_team, "resource_team"),
    ] {
        if !token.is_empty() {
            tracer.add(rule, token, field, 0.9);
        }
    }
    if let Some(fps) = meta.fps {
        tracer.add("fps", &fps.to_string(), "fps", 0.9);
    }
    if let Some(id) = &meta.media_id {
        tracer.add("media_id", id, "media_id", 0.95);
    }
}

fn trace_applied_words(tracer: &mut Tracer, words: &[String]) {
    for word in words {
        tracer.add("custom_word", word, "apply_words", 1.0);
    }
}

/// Recognize metadata from a title and optional subtitle.
///
/// Custom rules are applied to both fields before parsing. The default entry
/// point does not allocate a trace.
#[must_use]
pub fn recognize_title(title: &str, subtitle: &str, rules: &CustomWordRules) -> MetaInfo {
    recognize_title_impl(title, subtitle, rules, Tracer::disabled())
}

/// Like [`recognize_title`], but records an explainable [`RecognitionTrace`].
#[must_use]
pub fn recognize_title_with_trace(
    title: &str,
    subtitle: &str,
    rules: &CustomWordRules,
) -> MetaInfo {
    recognize_title_impl(title, subtitle, rules, Tracer::enabled())
}

fn recognize_title_impl(
    title: &str,
    subtitle: &str,
    rules: &CustomWordRules,
    mut tracer: Tracer,
) -> MetaInfo {
    if rules.is_empty() {
        let mut meta = title::parse_title_internal(title, subtitle, false, &mut tracer);
        meta.title = title.to_owned();
        meta.subtitle = subtitle.to_owned();
        meta.original_name = meta.name.clone();
        add_result_trace(&mut tracer, &meta);
        meta.trace = tracer.into_trace();
        meta.finalize_display();
        return meta;
    }
    let (parsed_title, parsed_subtitle, applied) = rules.apply(title, subtitle);
    trace_applied_words(&mut tracer, &applied);
    let mut meta = title::parse_title_internal(&parsed_title, &parsed_subtitle, false, &mut tracer);
    meta.title = title.to_string();
    meta.subtitle = parsed_subtitle;
    meta.apply_words = applied.clone();
    if applied.is_empty() {
        meta.original_name = meta.name.clone();
    } else {
        let mut original_tracer = Tracer::disabled();
        let original = title::parse_title_internal(title, subtitle, false, &mut original_tracer);
        meta.original_name = original.name;
    }
    add_result_trace(&mut tracer, &meta);
    meta.trace = tracer.into_trace();
    meta.finalize_display();
    meta
}

/// Recognize metadata from a filesystem path (file or directory).
///
/// Backslashes are normalized, common media extensions are stripped from
/// file-like last segments, and parent directory title/year/season context is
/// merged. The default entry point does not allocate a trace.
#[must_use]
pub fn recognize_path(path: &str, rules: &CustomWordRules) -> MetaInfo {
    recognize_path_impl(path, rules, Tracer::disabled())
}

/// Like [`recognize_path`], but records an explainable [`RecognitionTrace`].
#[must_use]
pub fn recognize_path_with_trace(path: &str, rules: &CustomWordRules) -> MetaInfo {
    recognize_path_impl(path, rules, Tracer::enabled())
}

fn recognize_path_impl(path: &str, rules: &CustomWordRules, mut tracer: Tracer) -> MetaInfo {
    let (parsed_path, _subtitle, applied) = rules.apply(path, "");
    trace_applied_words(&mut tracer, &applied);
    let mut meta = path::parse_path_internal(&parsed_path, &mut tracer);
    meta.title = path.to_string();
    meta.apply_words = applied.clone();
    if applied.is_empty() {
        meta.original_name = meta.name.clone();
    } else {
        let mut original_tracer = Tracer::disabled();
        let original = path::parse_path_internal(path, &mut original_tracer);
        meta.original_name = original.name;
    }
    add_result_trace(&mut tracer, &meta);
    meta.trace = tracer.into_trace();
    meta.finalize_display();
    meta
}

#[cfg(test)]
mod static_pattern_tests {
    use super::*;

    #[test]
    fn all_static_regexes_compile() {
        let _ = &*RE_TRACE_YEAR;
    }
}
