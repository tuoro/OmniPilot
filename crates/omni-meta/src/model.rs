//! Public recognition result types.

use std::fmt;

use omni_core::MediaType;
use serde::{Deserialize, Serialize};

/// Maximum number of entries materialised in [`MetaInfo::season_list`] and
/// [`MetaInfo::episode_list`]. Ranges beyond this bound are truncated so a
/// hostile input such as `S01-S999999` cannot exhaust memory.
pub const MAX_LIST_ENTRIES: usize = 1000;
/// 允许的最大季号（超过视为恶意/脏数据并拒绝）。
pub(crate) const MAX_SEASON: i64 = 10_000;
/// 允许的最大集号（超过视为恶意/脏数据并拒绝）。
pub(crate) const MAX_EPISODE: i64 = 100_000;

/// Recognised metadata for one media title or file path.
///
/// All textual fields default to an empty string and all numeric/optional
/// fields default to `None`, so partial JSON documents deserialize cleanly.
/// The media category defaults to `unknown`.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct MetaInfo {
    /// Strongly typed media category. Serialized as `type` using English snake_case.
    #[serde(rename = "type", alias = "media_type")]
    pub media_type: MediaType,
    /// Whether the title carries anime naming signals.
    pub is_anime: bool,
    /// Chinese title.
    pub cn_name: String,
    /// English (or romaji/kana) title.
    pub en_name: String,
    /// Preferred display name: Chinese when it is pure Chinese, otherwise English.
    pub name: String,
    /// Name parsed before custom-word replacements were applied.
    pub original_name: String,
    /// Original title/path handed to the recognizer.
    pub title: String,
    /// Subtitle after custom-word replacements.
    pub subtitle: String,
    /// Release year (four digits) when one was found.
    pub year: String,
    /// Part marker such as `PartA`.
    pub part: String,
    /// First recognised season number.
    pub begin_season: Option<i64>,
    /// Last recognised season number for season ranges.
    pub end_season: Option<i64>,
    /// Season numbers covered (bounded to [`MAX_LIST_ENTRIES`]).
    pub season_list: Vec<i64>,
    /// First recognised episode number.
    pub begin_episode: Option<i64>,
    /// Last recognised episode number for episode ranges.
    pub end_episode: Option<i64>,
    /// Episode numbers covered (bounded to [`MAX_LIST_ENTRIES`]).
    pub episode_list: Vec<i64>,
    /// Total episode count when obvious.
    pub total_episode: Option<i64>,
    /// Display season such as `S01` or `S01-S02`.
    pub season: String,
    /// Display episode such as `E01` or `E13-E14`.
    pub episode: String,
    /// Combined display string such as `S01 E01`.
    pub season_episode: String,
    /// Combined resource edition (`resource_type` + `resource_effect`).
    pub resource_type: String,
    /// Resource effect such as `HDR`, `HDRVivid`, `DoVi`, `10bit`.
    pub resource_effect: String,
    /// Resolution marker such as `1080p`.
    pub resource_pix: String,
    /// Video codec such as `H265`, `x265 10bit`.
    pub video_encode: String,
    /// Audio codec such as `AAC 2.0`, `DTS-HD MA 5.1`.
    pub audio_encode: String,
    /// Release group / fansub group.
    pub resource_team: String,
    /// Streaming platform source such as `Amazon`.
    pub web_source: String,
    /// Frames per second when explicitly tagged.
    pub fps: Option<u32>,
    /// Custom word rules that actually changed the input.
    pub apply_words: Vec<String>,
    /// Unified media source (`tmdb`, `bangumi`, `anilist`).
    pub media_source: Option<String>,
    /// Native media id for [`MetaInfo::media_source`].
    pub media_id: Option<String>,
    /// Recognition confidence in the range `0.0..=1.0`.
    pub confidence: f32,
    /// Optional trace, only populated by `*_with_trace` entry points.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<RecognitionTrace>,
}

impl MetaInfo {
    /// Combined edition display: `resource_type` + `resource_effect`.
    #[must_use]
    pub fn edition(&self) -> String {
        [self.resource_type.trim(), self.resource_effect.trim()]
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Recompute display and derived fields from the numeric season/episode fields.
    pub(crate) fn finalize_display(&mut self) {
        if let (Some(begin), Some(end)) = (self.begin_season, self.end_season) {
            if end < begin {
                self.end_season = None;
            }
        }
        if let (Some(begin), Some(end)) = (self.begin_episode, self.end_episode) {
            if end < begin {
                self.end_episode = None;
            }
        }
        if self.begin_season.is_some() {
            self.season = match self.end_season {
                Some(end) if Some(end) != self.begin_season => {
                    format!("S{:02}-S{:02}", self.begin_season.unwrap_or(0), end)
                }
                _ => format!("S{:02}", self.begin_season.unwrap_or(0)),
            };
        } else if self.media_type == MediaType::Tv {
            self.season = "S01".to_string();
        } else {
            self.season.clear();
        }

        self.episode = match (self.begin_episode, self.end_episode) {
            (Some(begin), Some(end)) if end != begin => format!("E{begin:02}-E{end:02}"),
            (Some(begin), _) => format!("E{begin:02}"),
            _ => String::new(),
        };

        self.season_episode = if self.media_type == MediaType::Tv {
            [self.season.as_str(), self.episode.as_str()]
                .iter()
                .filter(|part| !part.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            String::new()
        };

        self.season_list = build_range(self.begin_season, self.end_season, MAX_SEASON);
        if self.season_list.is_empty() && self.media_type == MediaType::Tv {
            self.season_list.push(1);
        }
        self.episode_list = build_range(self.begin_episode, self.end_episode, MAX_EPISODE);
        if self.total_episode.is_none() && !self.episode_list.is_empty() {
            self.total_episode = Some(self.episode_list.len() as i64);
        }
        if self.total_episode.is_some_and(|total| total < 0) {
            self.total_episode = Some(if self.episode_list.is_empty() {
                0
            } else {
                self.episode_list.len() as i64
            });
        }

        let edition = self.edition();
        if !edition.is_empty() {
            self.resource_type = edition;
        }
    }
}

fn build_range(begin: Option<i64>, end: Option<i64>, max_value: i64) -> Vec<i64> {
    let Some(start) = begin else {
        return Vec::new();
    };
    if start < 0 || start > max_value {
        return Vec::new();
    }
    let finish = end.unwrap_or(start).min(max_value);
    if finish < start {
        return Vec::new();
    }
    let count = finish
        .saturating_sub(start)
        .saturating_add(1)
        .min(MAX_LIST_ENTRIES as i64);
    let count = usize::try_from(count).unwrap_or(0);
    (0..count)
        .filter_map(|offset| {
            i64::try_from(offset)
                .ok()
                .and_then(|offset| start.checked_add(offset))
        })
        .collect()
}

impl fmt::Display for MetaInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = if self.name.is_empty() {
            self.title.as_str()
        } else {
            self.name.as_str()
        };
        write!(f, "{name}")?;
        if !self.year.is_empty() {
            write!(f, " ({})", self.year)?;
        }
        if !self.season_episode.is_empty() {
            write!(f, " {}", self.season_episode)?;
        }
        Ok(())
    }
}

/// One explainable recognition step.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TraceEntry {
    /// Name of the rule or heuristic that fired (e.g. `year`, `custom_word`).
    pub rule: String,
    /// Matched token or value.
    pub token: String,
    /// Resulting field name.
    pub field: String,
    /// Confidence contributed by this step.
    pub confidence: f32,
}

/// Bounded, optional explanation of how a result was produced.
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct RecognitionTrace {
    /// Ordered trace entries.
    pub entries: Vec<TraceEntry>,
}

impl RecognitionTrace {
    /// Create an empty trace.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one trace entry.
    pub fn push(
        &mut self,
        rule: impl Into<String>,
        token: impl Into<String>,
        field: impl Into<String>,
        confidence: f32,
    ) {
        self.entries.push(TraceEntry {
            rule: rule.into(),
            token: token.into(),
            field: field.into(),
            confidence,
        });
    }

    /// Number of recorded entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entry was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Optional tracer. When disabled it holds no allocation and every call is a
/// cheap branch, so the default entry points pay no trace overhead.
pub(crate) struct Tracer {
    trace: Option<RecognitionTrace>,
}

impl Tracer {
    pub(crate) fn disabled() -> Self {
        Self { trace: None }
    }

    pub(crate) fn enabled() -> Self {
        Self {
            trace: Some(RecognitionTrace::default()),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.trace.is_some()
    }

    pub(crate) fn add(&mut self, rule: &str, token: &str, field: &str, confidence: f32) {
        if let Some(trace) = self.trace.as_mut() {
            trace.push(rule, token, field, confidence);
        }
    }

    pub(crate) fn into_trace(self) -> Option<RecognitionTrace> {
        self.trace
    }
}
