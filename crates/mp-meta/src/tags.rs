//! Single-pass multi-keyword tag scanning with Aho-Corasick.
//!
//! The token parser handles contextual tags (channels, combined editions,
//! ordering). This scanner is a linear fallback that fills fields the token
//! parser could not determine and provides web-source and anime-keyword
//! detection without any backtracking regular expressions.

use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Source,
    Pix,
    Video,
    Audio,
    Effect,
    Web,
    Anime,
}

struct Pattern {
    text: &'static str,
    kind: Kind,
    canonical: &'static str,
}

const fn pattern(text: &'static str, kind: Kind, canonical: &'static str) -> Pattern {
    Pattern {
        text,
        kind,
        canonical,
    }
}

#[rustfmt::skip]
static PATTERNS: &[Pattern] = &[
    // Resource sources (longest keywords first for leftmost-longest matching).
    pattern("uhd bluray remux", Kind::Source, "UHD BluRay REMUX"),
    pattern("uhd blu-ray remux", Kind::Source, "UHD BluRay REMUX"),
    pattern("bluray remux", Kind::Source, "BluRay REMUX"),
    pattern("blu-ray remux", Kind::Source, "BluRay REMUX"),
    pattern("uhd bluray", Kind::Source, "UHD BluRay"),
    pattern("uhd blu-ray", Kind::Source, "UHD BluRay"),
    pattern("bluray", Kind::Source, "BluRay"),
    pattern("blu-ray", Kind::Source, "BluRay"),
    pattern("bdrip", Kind::Source, "BDRIP"),
    pattern("bd-rip", Kind::Source, "BDRIP"),
    pattern("web-dl", Kind::Source, "WEB-DL"),
    pattern("webdl", Kind::Source, "WEB-DL"),
    pattern("webrip", Kind::Source, "WEBRip"),
    pattern("web-rip", Kind::Source, "WEBRip"),
    pattern("hdtvrip", Kind::Source, "HDTVRip"),
    pattern("hdtv", Kind::Source, "HDTV"),
    pattern("dvdrip", Kind::Source, "DVDRip"),
    pattern("hddvd", Kind::Source, "HDDVD"),
    pattern("hdrip", Kind::Source, "HDRip"),
    pattern("remux", Kind::Source, "REMUX"),
    pattern("uhdtv", Kind::Source, "UHDTV"),
    pattern("uhd", Kind::Source, "UHD"),
    pattern("bd", Kind::Source, "BD"),
    // Resolution.
    pattern("2160p", Kind::Pix, "2160p"),
    pattern("1440p", Kind::Pix, "1440p"),
    pattern("1080p", Kind::Pix, "1080p"),
    pattern("1080i", Kind::Pix, "1080i"),
    pattern("720p", Kind::Pix, "720p"),
    pattern("480p", Kind::Pix, "480p"),
    pattern("4k", Kind::Pix, "4k"),
    // Video codecs.
    pattern("h.264", Kind::Video, "H264"),
    pattern("h.265", Kind::Video, "H265"),
    pattern("h264", Kind::Video, "H264"),
    pattern("h265", Kind::Video, "H265"),
    pattern("x264", Kind::Video, "x264"),
    pattern("x265", Kind::Video, "x265"),
    pattern("hevc", Kind::Video, "HEVC"),
    pattern("avc", Kind::Video, "AVC"),
    pattern("av1", Kind::Video, "AV1"),
    pattern("xvid", Kind::Video, "XVID"),
    pattern("divx", Kind::Video, "DIVX"),
    // Audio codecs.
    pattern("dts-hd", Kind::Audio, "DTS-HD"),
    pattern("truehd", Kind::Audio, "TrueHD"),
    pattern("eac3", Kind::Audio, "EAC3"),
    pattern("ac3", Kind::Audio, "AC3"),
    pattern("aac", Kind::Audio, "AAC"),
    pattern("ddp", Kind::Audio, "DDP"),
    pattern("dd+", Kind::Audio, "DD+"),
    pattern("atmos", Kind::Audio, "Atmos"),
    pattern("dts", Kind::Audio, "DTS"),
    pattern("flac", Kind::Audio, "FLAC"),
    pattern("opus", Kind::Audio, "OPUS"),
    pattern("lpcm", Kind::Audio, "LPCM"),
    pattern("mp3", Kind::Audio, "MP3"),
    pattern("dd", Kind::Audio, "DD"),
    // Effects.
    pattern("hdrvivid", Kind::Effect, "HDRVivid"),
    pattern("hdr10+", Kind::Effect, "HDR10+"),
    pattern("hdr10", Kind::Effect, "HDR10"),
    pattern("dovi", Kind::Effect, "DoVi"),
    pattern("hdr", Kind::Effect, "HDR"),
    pattern("hlg", Kind::Effect, "HLG"),
    pattern("sdr", Kind::Effect, "SDR"),
    pattern("dv", Kind::Effect, "DV"),
    // Web sources.
    pattern("amzn", Kind::Web, "Amazon"),
    pattern("amazon", Kind::Web, "Amazon"),
    pattern("netflix", Kind::Web, "Netflix"),
    pattern("nf", Kind::Web, "Netflix"),
    pattern("crunchyroll", Kind::Web, "Crunchyroll"),
    pattern("cr", Kind::Web, "Crunchyroll"),
    pattern("hmax", Kind::Web, "Max"),
    pattern("hbo max", Kind::Web, "Max"),
    pattern("disney+", Kind::Web, "Disney+"),
    pattern("hulu", Kind::Web, "Hulu"),
    pattern("kktv", Kind::Web, "KKTV"),
    pattern("mgtv", Kind::Web, "MGTV"),
    pattern("b-global", Kind::Web, "B-Global"),
    pattern("baha", Kind::Web, "Baha"),
    pattern("adweb", Kind::Web, "ADWeb"),
    // Anime signals (Chinese keywords are boundary-free).
    pattern("字幕组", Kind::Anime, ""),
    pattern("字幕社", Kind::Anime, ""),
    pattern("新番", Kind::Anime, ""),
    pattern("国漫", Kind::Anime, ""),
    pattern("番剧", Kind::Anime, ""),
    pattern("动画", Kind::Anime, ""),
    pattern("动漫", Kind::Anime, ""),
    pattern("anime", Kind::Anime, ""),
];

struct Matcher {
    automaton: Option<AhoCorasick>,
}

static MATCHER: LazyLock<Matcher> = LazyLock::new(|| {
    let texts = PATTERNS.iter().map(|item| item.text).collect::<Vec<_>>();
    let automaton = AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::LeftmostLongest)
        .build(&texts)
        .ok();
    Matcher { automaton }
});

/// Result of the single-pass keyword scan.
#[derive(Clone, Debug, Default)]
pub(crate) struct TagScan {
    pub(crate) source: String,
    pub(crate) pix: String,
    pub(crate) video: String,
    pub(crate) audio: String,
    pub(crate) effect: String,
    pub(crate) web_source: String,
    pub(crate) anime_keyword: bool,
}

fn boundary_ok(text: &str, start: usize, end: usize, pattern: &str) -> bool {
    // Short ASCII keywords need a non-alphanumeric boundary on both sides so
    // `nf` does not match inside `info` and `dv` does not match inside `adv`.
    let needs_boundary = pattern.is_ascii() && pattern.len() <= 4;
    if !needs_boundary {
        return true;
    }
    fn is_boundary(byte: u8) -> bool {
        byte.is_ascii_whitespace()
            || matches!(
                byte,
                b'.' | b'-'
                    | b'_'
                    | b'['
                    | b']'
                    | b'('
                    | b')'
                    | b'/'
                    | b','
                    | b';'
                    | b'|'
                    | b'&'
                    | b'+'
                    | b'~'
                    | b'#'
                    | b':'
                    | b'='
                    | b'{'
                    | b'}'
            )
    }
    let bytes = text.as_bytes();
    let before_ok = start == 0 || is_boundary(bytes[start - 1]);
    let after_ok = end >= bytes.len() || is_boundary(bytes[end]);
    before_ok && after_ok
}

/// Scan a raw title once for all known tag keywords.
pub(crate) fn scan_tags(text: &str) -> TagScan {
    let mut result = TagScan::default();
    let Some(automaton) = MATCHER.automaton.as_ref() else {
        return result;
    };
    for found in automaton.find_iter(text) {
        let Some(pattern) = PATTERNS.get(found.pattern().as_usize()) else {
            continue;
        };
        if !boundary_ok(text, found.start(), found.end(), pattern.text) {
            continue;
        }
        match pattern.kind {
            Kind::Source => {
                if result.source.is_empty() {
                    result.source = pattern.canonical.to_string();
                }
            }
            Kind::Pix => {
                if result.pix.is_empty() {
                    result.pix = pattern.canonical.to_string();
                }
            }
            Kind::Video => {
                if result.video.is_empty() {
                    result.video = pattern.canonical.to_string();
                }
            }
            Kind::Audio => {
                if result.audio.is_empty() {
                    result.audio = pattern.canonical.to_string();
                }
            }
            Kind::Effect => {
                if result.effect.is_empty() {
                    result.effect = pattern.canonical.to_string();
                }
            }
            Kind::Web => {
                if result.web_source.is_empty() {
                    result.web_source = pattern.canonical.to_string();
                }
            }
            Kind::Anime => result.anime_keyword = true,
        }
    }
    result
}
