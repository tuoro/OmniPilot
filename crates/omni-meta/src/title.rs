//! Title recognition: a linear token parser for live-action releases plus a
//! bracket-aware anime parser.
//!
//! The token parser follows the legacy `MetaVideo` state machine (name,
//! year, resolution, season, episode, source, codec, audio, fps). The anime
//! parser handles bracket-style fansub naming (`[字幕组] 标题 / Title - 01`).
//! Every regular expression is compiled once into a `LazyLock` and runs in
//! linear time.

use std::sync::LazyLock;

use omni_core::MediaType;
use regex::Regex;

use crate::model::{MAX_EPISODE, MAX_SEASON, MetaInfo, Tracer};
use crate::tags::scan_tags;

fn rx(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => panic!("invalid static regex {pattern:?}: {error}"),
    }
}

static RE_SEASON_FULL: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)^(?:Season\s+|S)(\d{1,3})(?:\s*\(\d{4}\))?$"));
fn valid_season(value: i64) -> bool {
    (0..=MAX_SEASON).contains(&value)
}

fn valid_episode(value: i64) -> bool {
    (0..=MAX_EPISODE).contains(&value)
}

static RE_BRACKET_DOT: LazyLock<Regex> = LazyLock::new(|| rx(r"[A-Za-z]+\..+(?:19|20)\d{2}"));
static RE_BRACKET_RESOURCE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)(?:2160|1080|720|480)[PIpi]|4K|UHD|Blu[\-.]?ray|REMUX|WEB[\-.]?DL|HDTV")
});
static RE_YEAR_RANGE: LazyLock<Regex> = LazyLock::new(|| rx(r"([\s.]+)(\d{4})-(\d{4})"));
static RE_FILE_SIZE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)([0-9.]+\s*[MGT]i?B)([^A-Za-z]|$)"));
static RE_DATE: LazyLock<Regex> = LazyLock::new(|| rx(r"\d{4}[\s._-]\d{1,2}[\s._-]\d{1,2}"));
static RE_CRC32: LazyLock<Regex> =
    LazyLock::new(|| rx(r"\[([0-9A-Fa-f]{8})\]|\(([0-9A-Fa-f]{8})\)|【([0-9A-Fa-f]{8})】"));
static RE_SEASON_SUFFIX: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)SEASON$"));
static RE_SEASON_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)S(\d{3})|^S(\d{1,3})$|S(\d{1,3})E"));
static RE_EPISODE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)EP?(\d{2,4})$|^EP?(\d{1,4})$|^S\d{1,2}EP?(\d{1,4})$|S\d{2}EP?(\d{2,4})")
});
static RE_EXPLICIT_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)^(?:S\d{1,2})?EP?\d{1,4}(?:-?EP?\d{1,4})*$"));
static RE_PART: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)^(?:PART[0-9ABI]{0,2}|CD[0-9]{0,2}|DVD[0-9]{0,2}|DISK[0-9]{0,2}|DISC[0-9]{0,2})$")
});
// 仅保留合理影视续集罗马数字（I..=X）；避免把 DV（Dolby Vision，恰为 505）、
// DL（WEB-DL）、DD/DC 等资源/特效缩写误判为罗马数字。
static RE_ROMAN: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:I|II|III|IV|V|VI|VII|VIII|IX|X)$"));
static RE_EFFECT: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)^(?:SDR|HDR\d*|HDRVIVID|DOLBY|DOVI|DV|3D|REPACK|HLG|HDR10P|VIVID|EDR|HQ)$")
});
static RE_SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)^(?:BLURAY|HDTV|UHDTV|HDDVD|WEBRIP|DVDRIP|BDRIP|BLU|WEB|BD|HDRIP|REMUX|UHD)$")
});
static RE_RESOURCES_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)^(?:BLURAY|HDTV|UHDTV|HDDVD|WEBRIP|DVDRIP|BDRIP|BLU|WEB|BD|HDRIP|REMUX|UHD|SDR|HDR\d*|HDRVIVID|DOLBY|DOVI|DV|3D|REPACK|HLG|HDR10P|VIVID|EDR|HQ)$",
    )
});
static RE_PIX: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)^[SBUHD]*(\d{3,4}[PI]+)|\d{3,4}X(\d{3,4})"));
static RE_PIX_K: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)(^[248]+K)"));
static RE_VIDEO: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)^(?:(H26[45])|(x26[45])|AVC|HEVC|VC\d?|MPEG\d?|Xvid|DivX|AV1|HDR\d*|AVS(?:\+|[23]))$")
});
static RE_AUDIO: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)^(DTS\d?|DTSHD|DTSHDMA|Atmos|TrueHD\d?|AC3|EAC3\d?|\dAudios?|DDP\d?|DD\+\d?|DD\d?|LPCM\d?|AAC\d?|FLAC\d?|HD\d?|MA\d?|HR\d?|Opus\d?|Vorbis\d?|AV[3S]A)$",
    )
});
static RE_FPS: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)(\d{2,3})FPS"));
static RE_NAME_NO_CHINESE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i).*版|.*字幕"));
static RE_NAME_MOVIE_WORDS: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)剧场版|劇場版|电影版|電影版"));
static RE_NAME_NOSTRING: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)^PTS|^JADE|^AOD|^CHC|^[A-Z]{1,4}TV[\-0-9UVHDK]*",
        r"|\d{1,2}th|\d{1,2}bit|IMAX|^3D|\s+3D|\s+DC$",
        r"|[第\s共]+[0-9一二三四五六七八九十\-\s]+季",
        r"|[第\s共]+[0-9一二三四五六七八九十百零\-\s]+[集话話]",
        r"|连载|日剧|美剧|电视剧|动画片|动漫|欧美|西德|日韩|超高清|高清|无水印|下载|蓝光|翡翠台|梦幻天堂·龙网|★?\d*月?新番",
        r"|最终季|合集|[多中国英葡法俄日韩德意西印泰台港粤双文语简繁体特效内封官译外挂]+字幕|版本|出品|台版|港版|\w+字幕组|\w+字幕社",
        r"|未删减版|UNCUT$|UNRATE$|WITH EXTRAS$|RERIP$|SUBBED$|PROPER$|REPACK$|SEASON$|EPISODE$|Complete$|Extended$|Extended Version$",
        r"|S\d{2}\s*-\s*S\d{2}|S\d{2}|\s+S\d{1,2}|EP?\d{2,4}\s*-\s*EP?\d{2,4}|EP?\d{2,4}|\s+EP?\d{1,4}",
        r"|CD[\s.]*[1-9]|DVD[\s.]*[1-9]|DISK[\s.]*[1-9]|DISC[\s.]*[1-9]",
        r"|[248]K|\d{3,4}[PIX]+",
        r"|\s+GB"
    ))
});
static RE_SPACES: LazyLock<Regex> = LazyLock::new(|| rx(r"\s+"));
static RE_TEAM_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| rx(r"-([A-Za-z0-9@]{2,24})\s*(?:\[[^\]]*\])?\s*$"));

// --- subtitle helpers -------------------------------------------------------
static RE_SUB_EPISODE_WORD: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)Episode\s+(\d{1,4})"));
static RE_SUB_SEASON_ALL: LazyLock<Regex> =
    LazyLock::new(|| rx(r"[全共]\s*([0-9一二三四五六七八九十]+)\s*季"));
static RE_SUB_SEASON: LazyLock<Regex> =
    LazyLock::new(|| rx(r"第\s*([0-9一二三四五六七八九十S\-]+)\s*季"));
static RE_SUB_EPISODE_BETWEEN: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"第\s*([0-9一二三四五六七八九十]+)\s*[集话話期幕]?\s*-\s*第?\s*([0-9一二三四五六七八九十]+)\s*[集话話期幕]",
    )
});
static RE_SUB_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"第\s*([0-9一二三四五六七八九十百零EP\-]+)\s*[集话話期幕]"));
static RE_SUB_EPISODE_ALL: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"([0-9一二三四五六七八九十]+)\s*[集话話期幕]\s*全|[全共]\s*([0-9一二三四五六七八九十]+)\s*[集话話期幕]",
    )
});
static RE_SUB_RANGE_FIN: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)(\d{1,4})\s*-\s*(\d{1,4})\s*(?:fin|end)"));
static RE_SUB_HAS_MARKER: LazyLock<Regex> = LazyLock::new(|| rx(r"[全第季集话話期幕]"));

// --- anime helpers ----------------------------------------------------------
static RE_ANIME_DASH_EPISODE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\s+-\s+[\dv]{1,4}\s+"));
static RE_ANIME_VIDEO_SEASON_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)S\d{2}\s*-\s*S\d{2}|S\d{2}|\s+S\d{1,2}|EP?\d{2,4}\s*-\s*EP?\d{2,4}|EP?\d{2,4}|\s+EP?\d{1,4}",
    )
});
static RE_ANIME_CN_SEASON: LazyLock<Regex> =
    LazyLock::new(|| rx(r"第\s*([0-9一二三四五六七八九十]+)\s*[季期]"));
static RE_ANIME_SEASON_WORD: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bSeason\s*(\d{1,3})\b"));
static RE_ANIME_S_SEASON: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)(?:^|[^A-Za-z0-9])S(\d{1,2})(?:[^A-Za-z0-9]|$)"));
static RE_ANIME_EP_CN: LazyLock<Regex> = LazyLock::new(|| rx(r"第\s*0*(\d{1,4})\s*[集话話]"));
static RE_ANIME_TV_EP: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)TV\s+0*(\d{1,4})(?:\s*-\s*0*(\d{1,4}))?(?:\s*(?:Fin|END))?"));
static RE_ANIME_DASH_EP: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)\s+-\s+0*(\d{1,4})(?:v\d+)?(?:\s|$|\[|\(|\))"));
static RE_ANIME_BRACKET_EP: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)^(?:TV\s+)?0*(\d{1,4})(?:v\d+)?(?:\s*[-~]\s*0*(\d{1,4}))?(?:\s*(?:Fin|END))?$")
});
static RE_ANIME_PIX: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)(\d{3,4}[pi])(?:[^A-Za-z0-9]|$)"));
static RE_ANIME_DIM: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)(\d{3,4})x(\d{3,4})"));
static RE_ANIME_4K: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)(?:^|[^A-Za-z0-9])4k(?:[^A-Za-z0-9]|$)"));
static RE_ANIME_CUT_DASH: LazyLock<Regex> = LazyLock::new(|| rx(r"\s+-\s+\d.*$"));
static RE_PAREN_CONTENT: LazyLock<Regex> = LazyLock::new(|| rx(r"\([^)]*\)|（[^）]*）"));
static RE_ANIME_CLEAN_CN_SEASON: LazyLock<Regex> =
    LazyLock::new(|| rx(r"第\s*[0-9一二三四五六七八九十]+\s*[季期]"));
static RE_ANIME_CLEAN_SEASON_WORD: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)\bSeason\s*\d{1,3}\b"));
static RE_ANIME_CLEAN_S: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)(?:^|\s)S\d{1,3}(?:\s|$)"));
static RE_ANIME_CLEAN_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)第\s*\d{1,4}\s*[集话話]|(?:^|\s)(?:TV\s+)?\d{1,4}(?:v\d+)?(?:\s*[-~]\s*\d{1,4})?(?:\s*(?:Fin|END))?(?:\s|$)",
    )
});
static RE_ANIME_TAG_WORD: LazyLock<Regex> = LazyLock::new(|| {
    rx(
        r"(?i)^(?:2160p|1080[pi]?|720p|480p|1440p|4k|uhd|uhdtv|bluray|blu-ray|bdrip|bd-rip|web-dl|webdl|webrip|hdtv|hdtvrip|hdtvrip|remux|h26[45]|x26[45]|h\.26[45]|hevc(?:-10bit)?|avc|av1|xvid|divx|aac|ac3|eac3|ddp\d*|dd\+?\d*|dts(?:-hd)?|truehd|flac|opus|lpcm|mp3|hdr\d*\+?|dovi|dv|hlg|sdr|10bit|8bit|hdrvivid|baha|cht|gb|mp4|mkv|assx?\d*|webrip.*|hevc.*|x264.*|1080p.*|tv|series|movie|animation|animations|anime|fin|end|part\d*|s\d{1,2}|\d{3,4}x\d{3,4}|\d+)$",
    )
});
static RE_YEAR_TOKEN: LazyLock<Regex> = LazyLock::new(|| rx(r"^\d{4}$"));

static PINYIN: LazyLock<std::collections::HashSet<&'static str>> = LazyLock::new(|| {
    [
        "a", "ai", "an", "ang", "ao", "ba", "bai", "ban", "bang", "bao", "bei", "ben", "beng",
        "bi", "bian", "biao", "bie", "bin", "bing", "bo", "bu", "ca", "cai", "can", "cang", "cao",
        "ce", "cen", "ceng", "cha", "chai", "chan", "chang", "chao", "che", "chen", "cheng", "chi",
        "chong", "chou", "chu", "chua", "chuai", "chuan", "chuang", "chui", "chun", "chuo", "ci",
        "cong", "cou", "cu", "cuan", "cui", "cun", "cuo", "da", "dai", "dan", "dang", "dao", "de",
        "dei", "den", "deng", "di", "dia", "dian", "diao", "die", "ding", "diu", "dong", "dou",
        "du", "duan", "dui", "dun", "duo", "e", "ei", "en", "er", "fa", "fan", "fang", "fei",
        "fen", "feng", "fiao", "fo", "fou", "fu", "ga", "gai", "gan", "gang", "gao", "ge", "gei",
        "gen", "geng", "gong", "gou", "gu", "gua", "guai", "guan", "guang", "gui", "gun", "guo",
        "ha", "hai", "han", "hang", "hao", "he", "hei", "hen", "heng", "hong", "hou", "hu", "hua",
        "huai", "huan", "huang", "hui", "hun", "huo", "ji", "jia", "jian", "jiang", "jiao", "jie",
        "jin", "jing", "jiong", "jiu", "ju", "juan", "jun", "jve", "ka", "kai", "kan", "kang",
        "kao", "ke", "kei", "ken", "keng", "kong", "kou", "ku", "kua", "kuai", "kuan", "kuang",
        "kui", "kun", "kuo", "la", "lai", "lan", "lang", "lao", "le", "lei", "leng", "li", "lia",
        "lian", "liang", "liao", "lie", "lin", "ling", "liu", "lo", "long", "lou", "lu", "luan",
        "lun", "luo", "lv", "lve", "ma", "mai", "man", "mang", "mao", "me", "mei", "men", "meng",
        "mi", "mian", "miao", "mie", "min", "ming", "miu", "mo", "mou", "mu", "na", "nai", "nan",
        "nang", "nao", "ne", "nei", "nen", "neng", "ni", "nian", "niang", "niao", "nie", "nin",
        "ning", "niu", "nong", "nou", "nu", "nuan", "null", "nun", "nuo", "nv", "nve", "o", "ou",
        "pa", "pai", "pan", "pang", "pao", "pei", "pen", "peng", "pi", "pian", "piao", "pie",
        "pin", "ping", "po", "pou", "pu", "qi", "qia", "qian", "qiang", "qiao", "qie", "qin",
        "qing", "qiong", "qiu", "qu", "quan", "qun", "qve", "ran", "rang", "rao", "re", "ren",
        "reng", "ri", "rong", "rou", "ru", "ruan", "rui", "run", "ruo", "sa", "sai", "san", "sang",
        "sao", "se", "sen", "seng", "sha", "shai", "shan", "shang", "shao", "she", "shei", "shen",
        "sheng", "shi", "shou", "shu", "shua", "shuai", "shuan", "shuang", "shui", "shun", "shuo",
        "si", "song", "sou", "su", "suan", "sui", "sun", "suo", "ta", "tai", "tan", "tang", "tao",
        "te", "teng", "ti", "tian", "tiao", "tie", "ting", "tong", "tou", "tu", "tuan", "tui",
        "tun", "tuo", "wa", "wai", "wan", "wang", "wei", "wen", "weng", "wo", "wu", "xi", "xia",
        "xian", "xiang", "xiao", "xie", "xin", "xing", "xiong", "xiu", "xu", "xuan", "xun", "xve",
        "ya", "yan", "yang", "yao", "ye", "yi", "yin", "ying", "yo", "yong", "you", "yu", "yuan",
        "yun", "yve", "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng", "zha", "zhai",
        "zhan", "zhang", "zhao", "zhe", "zhei", "zhen", "zheng", "zhi", "zhong", "zhou", "zhu",
        "zhua", "zhuai", "zhuan", "zhuang", "zhui", "zhun", "zhuo", "zi", "zong", "zou", "zu",
        "zuan", "zui", "zun", "zuo",
    ]
    .into_iter()
    .collect()
});

fn contains_chinese(value: &str) -> bool {
    value
        .chars()
        .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
}

fn contains_kana(value: &str) -> bool {
    value
        .chars()
        .any(|ch| ('\u{3040}'..='\u{30ff}').contains(&ch))
}

fn is_all_chinese(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch == ' ' || ('\u{4e00}'..='\u{9fff}').contains(&ch))
}

/// Python-compatible `str.title()` (Unicode-aware).
pub(crate) fn title_case(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut previous_cased = false;
    for ch in value.chars() {
        if ch.is_alphabetic() {
            if previous_cased {
                for lower in ch.to_lowercase() {
                    out.push(lower);
                }
            } else {
                let mut upper = ch.to_uppercase();
                if let Some(first) = upper.next() {
                    out.push(first);
                }
                for rest in upper {
                    for lower in rest.to_lowercase() {
                        out.push(lower);
                    }
                }
            }
            previous_cased = true;
        } else {
            out.push(ch);
            previous_cased = false;
        }
    }
    out
}

fn all_digits(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())
}

fn is_numeric_token(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_numeric())
}

/// Structural anime-naming detection (same shape as upstream `is_anime`).
pub(crate) fn is_anime_title(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if has_anime_bracket_pair(name, '【', '】') {
        return true;
    }
    if RE_ANIME_DASH_EPISODE.is_match(name) {
        return true;
    }
    if RE_ANIME_VIDEO_SEASON_EPISODE.is_match(name) {
        return false;
    }
    has_anime_bracket_pair(name, '[', ']')
}

fn has_anime_bracket_pair(name: &str, open: char, close: char) -> bool {
    let chars = name.chars().collect::<Vec<_>>();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != open {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < chars.len() && chars[end] != close {
            end += 1;
        }
        if end >= chars.len() {
            return false;
        }
        let content = chars[index + 1..end].iter().collect::<String>();
        let next = end + 1;
        let mut after = next;
        while after < chars.len() && chars[after].is_whitespace() {
            after += 1;
        }
        if after < chars.len() && chars[after] == open && !content.is_empty() {
            let valid = content.chars().all(|ch| {
                ch.is_ascii_digit()
                    || matches!(ch.to_ascii_uppercase(), 'X' | 'V' | 'P' | 'I' | '+' | '-')
            });
            let resolution_like = {
                let trimmed = content.trim_end_matches(['P', 'I', 'p', 'i']);
                !trimmed.is_empty()
                    && trimmed.chars().all(|ch| ch.is_ascii_digit())
                    && trimmed.len() != content.len()
            };
            if valid && !resolution_like {
                return true;
            }
        }
        index = end + 1;
    }
    false
}

struct Tokens {
    items: Vec<String>,
    index: usize,
}

impl Tokens {
    fn new(text: &str) -> Self {
        Self {
            items: split_tokens(text),
            index: 0,
        }
    }

    fn cur(&self) -> Option<&str> {
        self.items.get(self.index).map(String::as_str)
    }

    fn peek(&self) -> Option<&str> {
        self.items.get(self.index + 1).map(String::as_str)
    }

    fn prev(&self) -> Option<&str> {
        if self.index == 0 {
            None
        } else {
            self.items.get(self.index - 1).map(String::as_str)
        }
    }

    fn get_next(&mut self) -> Option<String> {
        let token = self.cur().map(str::to_string);
        if token.is_some() {
            self.index += 1;
        }
        token
    }
}

fn is_token_separator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '.' | '('
                | ')'
                | '['
                | ']'
                | '-'
                | '【'
                | '】'
                | '/'
                | '～'
                | ';'
                | '&'
                | '|'
                | '#'
                | '_'
                | '「'
                | '」'
                | '~'
        )
}

fn split_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if is_token_separator(ch) {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    None,
    EnglishName,
    ChineseName,
    NameSeasonWord,
    Part,
    Year,
    Pix,
    Season,
    SeasonMarker,
    Episode,
    EpisodeMarker,
    Source,
    Effect,
    VideoEncode,
    AudioEncode,
    Fps,
}

struct VideoState {
    cn_name: String,
    en_name: String,
    year: String,
    part: String,
    begin_season: Option<i64>,
    end_season: Option<i64>,
    begin_episode: Option<i64>,
    end_episode: Option<i64>,
    total_episode: Option<i64>,
    resource_pix: String,
    video_encode: String,
    audio_encode: String,
    fps: Option<u32>,
    web_source: String,
    sources: Vec<String>,
    effects: Vec<String>,
    pending_name: String,
    stop_name: bool,
    stop_cn_name: bool,
    bare_digit_episode: bool,
    last_kind: Kind,
    last_token: String,
    is_tv: bool,
    isfile: bool,
    org_string: String,
    org_string_lower: String,
}

impl VideoState {
    fn new(title: &str, isfile: bool) -> Self {
        Self {
            cn_name: String::new(),
            en_name: String::new(),
            year: String::new(),
            part: String::new(),
            begin_season: None,
            end_season: None,
            begin_episode: None,
            end_episode: None,
            total_episode: None,
            resource_pix: String::new(),
            video_encode: String::new(),
            audio_encode: String::new(),
            fps: None,
            web_source: String::new(),
            sources: Vec::new(),
            effects: Vec::new(),
            pending_name: String::new(),
            stop_name: false,
            stop_cn_name: false,
            bare_digit_episode: false,
            last_kind: Kind::None,
            last_token: String::new(),
            is_tv: false,
            isfile,
            org_string: title.to_string(),
            org_string_lower: title.to_lowercase(),
        }
    }

    fn name(&self) -> &str {
        if !self.cn_name.is_empty() && is_all_chinese(&self.cn_name) {
            &self.cn_name
        } else if !self.en_name.is_empty() {
            &self.en_name
        } else {
            &self.cn_name
        }
    }

    fn has_resource_type(&self) -> bool {
        !self.sources.is_empty()
    }

    fn append_source(&mut self, source: &str) {
        let name = match source.to_ascii_uppercase().as_str() {
            "BLURAY" => "BluRay",
            "HDTV" => "HDTV",
            "UHDTV" => "UHDTV",
            "HDDVD" => "HDDVD",
            "WEBRIP" => "WEBRip",
            "DVDRIP" => "DVDRip",
            "BDRIP" => "BDRIP",
            "BLU" => "BLU",
            "WEB" => "WEB",
            "BD" => "BD",
            "HDRIP" => "HDRip",
            "REMUX" => "REMUX",
            "UHD" => "UHD",
            _ => source,
        };
        if !self
            .sources
            .iter()
            .any(|item| item.eq_ignore_ascii_case(name))
        {
            self.sources.push(name.to_string());
        }
    }

    fn replace_last_source(&mut self, source: &str, replacement: &str) {
        if self
            .sources
            .last()
            .is_some_and(|item| item.eq_ignore_ascii_case(source))
        {
            self.sources.pop();
        }
        self.append_source(replacement);
    }
}

fn is_zero_title_token(token: &str, tokens: &Tokens) -> bool {
    if token != "0" {
        return false;
    }
    let Some(prev) = tokens.prev() else {
        return false;
    };
    if all_digits(prev) {
        return false;
    }
    let Some(next) = tokens.peek() else {
        return false;
    };
    if all_digits(next) && next.len() == 4 {
        return true;
    }
    RE_SEASON_TOKEN.is_match(next) || RE_EPISODE_TOKEN.is_match(next)
}

fn init_part(state: &mut VideoState, token: &str, tokens: &mut Tokens) -> bool {
    if state.name().is_empty() {
        return false;
    }
    if state.year.is_empty()
        && state.begin_season.is_none()
        && state.begin_episode.is_none()
        && state.resource_pix.is_empty()
        && !state.has_resource_type()
    {
        return false;
    }
    if !RE_PART.is_match(token) {
        return false;
    }
    if state.part.is_empty() {
        state.part = token.to_string();
    }
    if let Some(next) = tokens.cur().map(str::to_string) {
        let next_ok = (all_digits(&next)
            && (next.len() == 1 || (next.len() == 2 && next.starts_with('0'))))
            || matches!(
                next.to_ascii_uppercase().as_str(),
                "A" | "B" | "C" | "I" | "II" | "III"
            );
        if next_ok {
            state.part.push_str(&next);
            let _ = tokens.get_next();
        }
    }
    state.last_kind = Kind::Part;
    true
}

/// 循环结束时 flush 仍在 `pending_name` 中的名称 token（如单独的 `II`）。
/// 若它已被识别为年份则不得写入名称，避免把 `2024` 当作英文名。
fn flush_pending_name_at_end(state: &mut VideoState) {
    if state.pending_name.is_empty() {
        return;
    }
    if state.cn_name.is_empty() && state.pending_name != state.year {
        if state.en_name.is_empty() {
            state.en_name = state.pending_name.clone();
        } else {
            state.en_name.push(' ');
            state.en_name.push_str(&state.pending_name);
        }
        state.last_kind = Kind::EnglishName;
    }
    state.pending_name.clear();
}

fn init_name(state: &mut VideoState, token: &str, tokens: &mut Tokens) -> bool {
    if token.is_empty() {
        return false;
    }
    if !state.pending_name.is_empty() {
        if state.cn_name.is_empty() {
            if state.en_name.is_empty() {
                state.en_name = state.pending_name.clone();
            } else if state.pending_name != state.year {
                state.en_name.push(' ');
                state.en_name.push_str(&state.pending_name);
            }
            state.last_kind = Kind::EnglishName;
        }
        state.pending_name.clear();
    }
    if state.stop_name {
        return false;
    }
    if token.eq_ignore_ascii_case("AKA") {
        state.stop_name = true;
        return true;
    }
    if matches!(token, "共" | "第" | "季" | "集" | "话" | "話" | "期") {
        state.last_kind = Kind::NameSeasonWord;
        return false;
    }
    if contains_chinese(token) {
        state.last_kind = Kind::ChineseName;
        if state.cn_name.is_empty() {
            state.cn_name = token.to_string();
        } else if !state.stop_cn_name {
            let has_se_word = token
                .chars()
                .any(|ch| matches!(ch, '共' | '第' | '季' | '集' | '话' | '話' | '期'));
            if RE_NAME_MOVIE_WORDS.is_match(token)
                || (!RE_NAME_NO_CHINESE.is_match(token) && !has_se_word)
            {
                state.cn_name.push(' ');
                state.cn_name.push_str(token);
            }
            state.stop_cn_name = true;
        }
    } else {
        let is_roman = !RE_RESOURCES_TYPE.is_match(token) && RE_ROMAN.is_match(token);
        if all_digits(token) || is_roman {
            if state.last_kind == Kind::NameSeasonWord {
                return false;
            }
            if !state.name().is_empty() {
                if token.starts_with('0') && !is_zero_title_token(token, tokens) {
                    return false;
                }
                let numeric = token.parse::<i64>().unwrap_or(i64::MAX);
                if !is_roman && state.last_kind == Kind::ChineseName && numeric < 1900 {
                    return false;
                }
                if (all_digits(token) && token.len() < 4) || is_roman {
                    if state.last_kind == Kind::ChineseName {
                        state.cn_name.push(' ');
                        state.cn_name.push_str(token);
                    } else if state.last_kind == Kind::EnglishName {
                        state.en_name.push(' ');
                        state.en_name.push_str(token);
                    }
                    return true;
                } else if all_digits(token) && token.len() == 4 && state.pending_name.is_empty() {
                    state.pending_name = token.to_string();
                }
            } else if state.pending_name.is_empty() {
                state.pending_name = token.to_string();
            }
        } else if RE_SEASON_TOKEN.is_match(token) {
            if !state.en_name.is_empty() && RE_SEASON_SUFFIX.is_match(&state.en_name) {
                state.en_name.push(' ');
            }
            state.stop_name = true;
            return false;
        } else if RE_EPISODE_TOKEN.is_match(token)
            || RE_RESOURCES_TYPE.is_match(token)
            || RE_PIX.is_match(token)
        {
            state.stop_name = true;
            return false;
        } else {
            let suffix = format!(".{}", token.to_lowercase());
            if state.org_string_lower.ends_with(&suffix) {
                return false;
            }
            if state.en_name.is_empty() {
                state.en_name = token.to_string();
            } else {
                state.en_name.push(' ');
                state.en_name.push_str(token);
            }
            state.last_kind = Kind::EnglishName;
        }
    }
    false
}

fn init_year(state: &mut VideoState, token: &str) -> bool {
    if state.name().is_empty() || !all_digits(token) || token.len() != 4 {
        return false;
    }
    let Ok(year) = token.parse::<i64>() else {
        return false;
    };
    if !(1900 < year && year < 2050) {
        return false;
    }
    if !state.year.is_empty() {
        if !state.en_name.is_empty() {
            state.en_name = format!("{} {}", state.en_name.trim(), state.year);
        } else if !state.cn_name.is_empty() {
            state.cn_name = format!("{} {}", state.cn_name, state.year);
        }
    } else if !state.en_name.is_empty() && RE_SEASON_SUFFIX.is_match(&state.en_name) {
        state.en_name.push(' ');
    }
    state.year = token.to_string();
    state.last_kind = Kind::Year;
    state.stop_name = true;
    true
}

fn init_pix(state: &mut VideoState, token: &str) -> bool {
    if state.name().is_empty() {
        return false;
    }
    if let Some(caps) = RE_PIX.captures(token) {
        state.last_kind = Kind::Pix;
        state.stop_name = true;
        if state.resource_pix.is_empty() {
            if let Some(group) = caps.get(1) {
                state.resource_pix = group.as_str().to_lowercase();
            } else if let Some(group) = caps.get(2) {
                state.resource_pix = format!("{}p", group.as_str().to_lowercase());
            }
        }
        if all_digits(&state.resource_pix) {
            state.resource_pix.push('p');
        }
        return true;
    }
    if let Some(caps) = RE_PIX_K.captures(token) {
        state.last_kind = Kind::Pix;
        state.stop_name = true;
        if state.resource_pix.is_empty() {
            if let Some(group) = caps.get(1) {
                state.resource_pix = group.as_str().to_lowercase();
            }
        }
        return true;
    }
    false
}

fn init_season(state: &mut VideoState, token: &str) -> bool {
    let mut values = Vec::new();
    for caps in RE_SEASON_TOKEN.captures_iter(token) {
        if let Some(group) = caps.get(1).or_else(|| caps.get(2)).or_else(|| caps.get(3)) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_season(value) {
                    values.push(value);
                }
            }
        }
    }
    if !values.is_empty() {
        state.last_kind = Kind::Season;
        state.is_tv = true;
        state.stop_name = true;
        for value in values {
            if state.begin_season.is_none() {
                state.begin_season = Some(value);
            } else if Some(value) > state.begin_season {
                state.end_season = Some(value);
                if state.isfile {
                    if let (Some(begin), Some(end)) = (state.begin_season, state.end_season) {
                        if end - begin + 1 > 1 {
                            state.end_season = None;
                        }
                    }
                }
            }
        }
        return false;
    }
    if all_digits(token) {
        if state.last_kind == Kind::SeasonMarker && state.begin_season.is_none() && token.len() < 3
        {
            state.begin_season = token.parse::<i64>().ok();
            state.last_kind = Kind::Season;
            state.stop_name = true;
            state.is_tv = true;
            return true;
        }
    } else if token.eq_ignore_ascii_case("SEASON") && state.begin_season.is_none() {
        state.last_kind = Kind::SeasonMarker;
    } else if state.is_tv && state.begin_season.is_none() {
        state.begin_season = Some(1);
    }
    false
}

fn apply_explicit_episodes(state: &mut VideoState, token: &str, values: &[i64]) {
    if state.bare_digit_episode && re_explicit_full(token) {
        state.begin_episode = None;
        state.end_episode = None;
        state.total_episode = Some(0);
        state.bare_digit_episode = false;
    }
    for value in values {
        if state.begin_episode.is_none() {
            state.begin_episode = Some(*value);
            state.total_episode = Some(1);
        } else if Some(*value) > state.begin_episode {
            state.end_episode = Some(*value);
            if let (Some(begin), Some(end)) = (state.begin_episode, state.end_episode) {
                state.total_episode = Some(end - begin + 1);
                if state.isfile && end - begin + 1 > 2 {
                    state.end_episode = None;
                    state.total_episode = Some(1);
                }
            }
        }
    }
}

fn re_explicit_full(token: &str) -> bool {
    RE_EXPLICIT_EPISODE.is_match(token)
}

fn init_episode(state: &mut VideoState, token: &str) -> bool {
    let mut values = Vec::new();
    for caps in RE_EPISODE_TOKEN.captures_iter(token) {
        if let Some(group) = caps
            .get(1)
            .or_else(|| caps.get(2))
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(4))
        {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_episode(value) {
                    values.push(value);
                }
            }
        }
    }
    if !values.is_empty() {
        state.last_kind = Kind::Episode;
        state.stop_name = true;
        state.is_tv = true;
        apply_explicit_episodes(state, token, &values);
        return true;
    }
    if all_digits(token) {
        let value = token.parse::<i64>().unwrap_or(i64::MAX);
        if !valid_episode(value) {
            return false;
        }
        if state.begin_episode.is_some()
            && state.end_episode.is_none()
            && token.len() < 5
            && Some(value) > state.begin_episode
            && state.last_kind == Kind::Episode
        {
            state.end_episode = Some(value);
            if let Some(begin) = state.begin_episode {
                state.total_episode = Some(value - begin + 1);
                if state.isfile && value - begin + 1 > 2 {
                    state.end_episode = None;
                    state.total_episode = Some(1);
                }
            }
            state.is_tv = true;
            return true;
        } else if state.begin_episode.is_none()
            && 1 < token.len()
            && token.len() < 4
            && state.last_kind != Kind::Year
            && state.last_kind != Kind::VideoEncode
            && token != state.pending_name
        {
            state.begin_episode = Some(value);
            state.total_episode = Some(1);
            state.bare_digit_episode = true;
            state.last_kind = Kind::Episode;
            state.stop_name = true;
            state.is_tv = true;
            return true;
        } else if state.last_kind == Kind::EpisodeMarker
            && state.begin_episode.is_none()
            && token.len() < 5
        {
            state.begin_episode = Some(value);
            state.total_episode = Some(1);
            state.bare_digit_episode = false;
            state.last_kind = Kind::Episode;
            state.stop_name = true;
            state.is_tv = true;
            return true;
        }
    } else if token.eq_ignore_ascii_case("EPISODE") {
        state.last_kind = Kind::EpisodeMarker;
    }
    false
}

fn init_resource_type(state: &mut VideoState, token: &str) -> bool {
    if state.name().is_empty() {
        return false;
    }
    if token.eq_ignore_ascii_case("DL")
        && state.last_kind == Kind::Source
        && state.last_token == "WEB"
    {
        state.replace_last_source("WEB", "WEB-DL");
        return true;
    } else if token.eq_ignore_ascii_case("RAY")
        && state.last_kind == Kind::Source
        && state.last_token == "BLU"
    {
        state.replace_last_source("BLU", "BluRay");
        return true;
    } else if token.eq_ignore_ascii_case("WEBDL") {
        state.append_source("WEB-DL");
        return true;
    }
    if let Some(caps) = RE_SOURCE.captures(token) {
        state.stop_name = true;
        if let Some(group) = caps.get(0) {
            let source = group.as_str();
            state.append_source(source);
            state.last_kind = Kind::Source;
            state.last_token = source.to_ascii_uppercase();
        }
        return true;
    }
    if let Some(caps) = RE_EFFECT.captures(token) {
        state.stop_name = true;
        if let Some(group) = caps.get(0) {
            let effect = group.as_str();
            if !state.effects.iter().any(|item| item == effect) {
                state.effects.push(effect.to_string());
            }
            state.last_kind = Kind::Effect;
            state.last_token = effect.to_ascii_uppercase();
        }
        return true;
    }
    false
}

fn init_video_encode(state: &mut VideoState, token: &str) -> bool {
    if state.name().is_empty() {
        return false;
    }
    if state.year.is_empty()
        && state.resource_pix.is_empty()
        && !state.has_resource_type()
        && state.begin_season.is_none()
        && state.begin_episode.is_none()
    {
        return false;
    }
    if let Some(caps) = RE_VIDEO.captures(token) {
        state.stop_name = true;
        let matched = caps.get(0).map(|item| item.as_str()).unwrap_or(token);
        if state.video_encode.is_empty() {
            let value = if caps.get(1).is_some() {
                matched.to_ascii_uppercase()
            } else if caps.get(2).is_some() {
                matched.to_ascii_lowercase()
            } else {
                matched.to_ascii_uppercase()
            };
            state.video_encode = value;
            state.last_kind = Kind::VideoEncode;
            state.last_token = state.video_encode.clone();
        } else if state.video_encode == "10bit" {
            state.video_encode = format!("{} 10bit", matched.to_ascii_uppercase());
        } else if state.last_kind == Kind::VideoEncode
            && matches!(state.last_token.as_str(), "VC" | "MPEG")
        {
            state.video_encode = format!("{}{}", state.last_token, token);
        }
        return false;
    }
    if token.eq_ignore_ascii_case("H") || token.eq_ignore_ascii_case("X") {
        state.stop_name = true;
        let last = if token.eq_ignore_ascii_case("H") {
            "H".to_string()
        } else {
            "x".to_string()
        };
        state.last_kind = Kind::VideoEncode;
        state.last_token = last;
        return true;
    }
    if (token == "264" || token == "265")
        && state.last_kind == Kind::VideoEncode
        && (state.last_token == "H" || state.last_token == "x")
    {
        state.video_encode = format!("{}{}", state.last_token, token);
        return false;
    }
    if state.last_kind == Kind::VideoEncode
        && matches!(state.last_token.as_str(), "VC" | "MPEG")
        && is_numeric_token(token)
    {
        state.video_encode = format!("{}{}", state.last_token, token);
        return false;
    }
    if token.eq_ignore_ascii_case("10BIT") {
        state.last_kind = Kind::VideoEncode;
        if state.video_encode.is_empty() {
            state.video_encode = "10bit".to_string();
        } else {
            state.video_encode = format!("{} 10bit", state.video_encode);
        }
        return false;
    }
    false
}

fn init_audio_encode(state: &mut VideoState, token: &str) -> bool {
    if state.name().is_empty() {
        return false;
    }
    if state.year.is_empty()
        && state.resource_pix.is_empty()
        && !state.has_resource_type()
        && state.begin_season.is_none()
        && state.begin_episode.is_none()
    {
        return false;
    }
    if let Some(caps) = RE_AUDIO.captures(token) {
        state.stop_name = true;
        let matched = caps.get(1).map(|item| item.as_str()).unwrap_or(token);
        state.last_kind = Kind::AudioEncode;
        state.last_token = matched.to_ascii_uppercase();
        if state.audio_encode.is_empty() {
            state.audio_encode = matched.to_string();
        } else if state.audio_encode.eq_ignore_ascii_case("DTS") {
            state.audio_encode = format!("{}-{}", state.audio_encode, matched);
        } else {
            state.audio_encode = format!("{} {}", state.audio_encode, matched);
        }
        return true;
    }
    if is_numeric_token(token) && state.last_kind == Kind::AudioEncode {
        if !state.audio_encode.is_empty() {
            if is_numeric_token(&state.last_token) {
                state.audio_encode = format!("{}.{}", state.audio_encode, token);
            } else {
                let last_char = state.audio_encode.chars().last();
                let upper = state.audio_encode.to_ascii_uppercase();
                if let Some(last) = last_char.filter(|ch| ch.is_numeric()) {
                    if upper != "AC3" && upper != "EAC3" {
                        let head =
                            &state.audio_encode[..state.audio_encode.len() - last.len_utf8()];
                        state.audio_encode = format!("{} {}.{}", head, last, token);
                    } else {
                        state.audio_encode = format!("{} {}", state.audio_encode, token);
                    }
                } else {
                    state.audio_encode = format!("{} {}", state.audio_encode, token);
                }
            }
        }
        state.last_token = token.to_string();
    }
    false
}

fn init_fps(state: &mut VideoState, token: &str) -> bool {
    if state.name().is_empty() {
        return false;
    }
    if let Some(caps) = RE_FPS.captures(token) {
        state.stop_name = true;
        state.last_kind = Kind::Fps;
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<u32>() {
                state.fps = Some(value);
                state.last_token = format!("{value}FPS");
            }
        }
        return true;
    }
    false
}

fn strip_crc32(title: &str) -> String {
    RE_CRC32
        .replace_all(title, |caps: &regex::Captures<'_>| {
            let token = caps
                .get(1)
                .or_else(|| caps.get(2))
                .or_else(|| caps.get(3))
                .map(|item| item.as_str())
                .unwrap_or("");
            let has_digit = token.chars().any(|ch| ch.is_ascii_digit());
            let has_alpha = token.chars().any(|ch| ch.is_ascii_alphabetic());
            if token.len() == 8 && has_digit && has_alpha {
                String::new()
            } else {
                caps.get(0)
                    .map(|item| item.as_str().to_string())
                    .unwrap_or_default()
            }
        })
        .into_owned()
}

/// Whether the title ends with a known audio container extension.
fn has_audio_extension(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.rfind('.').is_some_and(|index| {
        let suffix = &trimmed[index + 1..];
        crate::path::AUDIO_EXTENSIONS
            .iter()
            .any(|extension| suffix.eq_ignore_ascii_case(extension))
    })
}

/// Parse a live-action (or generic) title with the token state machine.
fn parse_video(title: &str, subtitle: &str, isfile: bool, tracer: &mut Tracer) -> MetaInfo {
    let mut meta = MetaInfo::default();
    let original_title = title;
    if title.trim().is_empty() {
        meta.media_type = MediaType::Unknown;
        return meta;
    }
    if isfile && all_digits(title) && title.len() < 5 {
        if let Ok(value) = title.parse::<i64>() {
            meta.begin_episode = Some(value);
            meta.end_episode = None;
            meta.total_episode = Some(1);
            meta.media_type = MediaType::Tv;
            meta.subtitle = subtitle.to_string();
            meta.title = original_title.to_string();
            return meta;
        }
    }
    if let Some(caps) = RE_SEASON_FULL.captures(title.trim()) {
        meta.media_type = MediaType::Tv;
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_season(value) {
                    meta.begin_season = Some(value);
                    meta.total_episode = Some(0);
                }
            }
        }
        meta.title = original_title.to_string();
        meta.subtitle = subtitle.to_string();
        return meta;
    }

    let mut text = title.to_string();
    let first_bracket = title.char_indices().next().and_then(|(_, ch)| {
        if ch == '[' || ch == '【' {
            Some(ch)
        } else {
            None
        }
    });
    if let Some(open) = first_bracket {
        let close = if open == '[' { ']' } else { '】' };
        let open_len = open.len_utf8();
        if let Some(rel_end) = title[open_len..].find(close) {
            let end = open_len + rel_end;
            let content = &title[open_len..end];
            let rest = &title[end + close.len_utf8()..];
            if RE_BRACKET_DOT.is_match(content) && RE_BRACKET_RESOURCE.is_match(content) {
                text = format!("{content}{rest}");
            } else {
                text = rest.to_string();
            }
        }
    }
    text = RE_YEAR_RANGE.replace_all(&text, "${1}${2}").into_owned();
    text = RE_FILE_SIZE.replace_all(&text, "${2}").into_owned();
    text = RE_DATE.replace_all(&text, "").into_owned();
    text = strip_crc32(&text);

    let mut tokens = Tokens::new(&text);
    let mut state = VideoState::new(&text, isfile);
    let mut token = tokens.get_next();
    while let Some(current) = token {
        let mut handled = current.len() == 8
            && current.chars().all(|ch| ch.is_ascii_hexdigit())
            && current.chars().any(|ch| ch.is_ascii_digit())
            && current.chars().any(|ch| ch.is_ascii_alphabetic());
        if handled {
            state.stop_name = true;
        }
        if !handled {
            handled = init_part(&mut state, &current, &mut tokens);
        }
        if !handled {
            handled = init_name(&mut state, &current, &mut tokens);
        }
        if !handled {
            handled = init_year(&mut state, &current);
        }
        if !handled {
            handled = init_pix(&mut state, &current);
        }
        if !handled {
            handled = init_season(&mut state, &current);
        }
        if !handled {
            handled = init_episode(&mut state, &current);
        }
        if !handled {
            handled = init_resource_type(&mut state, &current);
        }
        if !handled {
            handled = init_video_encode(&mut state, &current);
        }
        if !handled {
            handled = init_audio_encode(&mut state, &current);
        }
        if !handled {
            let _ = init_fps(&mut state, &current);
        }
        token = tokens.get_next();
    }
    flush_pending_name_at_end(&mut state);

    if !state.effects.is_empty() {
        meta.resource_effect = state
            .effects
            .iter()
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
    }
    if !state.sources.is_empty() {
        meta.resource_type = state.sources.join(" ");
    }
    if meta.resource_type.contains("BluRay") && subtitle.to_ascii_uppercase().contains("DIY") {
        meta.resource_type = format!("{} DIY", meta.resource_type);
    }

    meta.year = state.year.clone();
    meta.begin_season = state.begin_season;
    meta.end_season = state.end_season;
    meta.begin_episode = state.begin_episode;
    meta.end_episode = state.end_episode;
    meta.total_episode = state.total_episode;
    meta.resource_pix = state.resource_pix;
    meta.video_encode = state.video_encode;
    meta.audio_encode = state.audio_encode;
    meta.fps = state.fps;
    meta.web_source = state.web_source;
    meta.part = if state.part.eq_ignore_ascii_case("PART") {
        String::new()
    } else {
        state.part
    };

    // Subtitle season/episode hints (never override title values).
    parse_subtitle(&mut meta, &state.org_string, tracer);
    if meta.begin_episode.is_none() && meta.total_episode.is_none() {
        parse_subtitle(&mut meta, subtitle, tracer);
    }

    let cn = fix_name(&mut meta, &state.cn_name);
    let en = fix_name(&mut meta, &state.en_name);
    meta.cn_name = cn.unwrap_or_default();
    meta.en_name = title_case(&en.unwrap_or_default());
    if meta.cn_name.is_empty() && !meta.en_name.is_empty() && !subtitle.is_empty() {
        let first = subtitle
            .split(|ch: char| ch.is_whitespace() || ch == '/' || ch == '|')
            .find(|part| !part.trim().is_empty())
            .map(str::trim)
            .unwrap_or("");
        let words = meta.en_name.to_lowercase();
        let words = words.split_whitespace().collect::<Vec<_>>();
        if !first.is_empty()
            && contains_chinese(first)
            && first
                .chars()
                .filter(|ch| contains_chinese(&ch.to_string()))
                .count()
                == words.len()
            && !words.is_empty()
            && words.iter().all(|word| PINYIN.contains(word))
        {
            meta.cn_name = first.to_string();
        }
    }

    meta.title = original_title.to_string();
    meta.subtitle = subtitle.to_string();
    // Season/episode markers are explicit TV evidence; an audio container suffix
    // alone (e.g. a release name ending in `.AAC`) is only a music signal when
    // no TV marker was found.
    meta.media_type = if state.is_tv || meta.begin_episode.is_some() || meta.begin_season.is_some()
    {
        MediaType::Tv
    } else if has_audio_extension(original_title) {
        MediaType::Music
    } else if !meta.cn_name.is_empty() || !meta.en_name.is_empty() {
        MediaType::Movie
    } else {
        MediaType::Unknown
    };
    meta.resource_team = match_team(original_title);
    meta
}

fn fix_name(meta: &mut MetaInfo, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let cleaned = RE_NAME_NOSTRING.replace_all(name, "");
    let cleaned = RE_SPACES.replace_all(cleaned.trim(), " ").into_owned();
    let mut result = Some(cleaned);
    if let Some(value) = result.clone() {
        if all_digits(&value) {
            if let Ok(number) = value.parse::<i64>() {
                if number < 1800
                    && meta.year.is_empty()
                    && meta.begin_season.is_none()
                    && meta.resource_pix.is_empty()
                    && meta.resource_type.is_empty()
                    && meta.audio_encode.is_empty()
                    && meta.video_encode.is_empty()
                {
                    if meta.begin_episode.is_none() {
                        meta.begin_episode = Some(number);
                        meta.total_episode = Some(1);
                        meta.media_type = MediaType::Tv;
                        result = None;
                    } else if meta.begin_season.is_none()
                        && meta.begin_episode.is_some_and(|begin| {
                            meta.end_episode
                                .is_some_and(|end| begin <= number && number <= end)
                        })
                    {
                        result = None;
                    }
                }
            }
        }
    }
    result
}

fn cn_to_i64(text: &str) -> Option<i64> {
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
    if chars.is_empty() {
        return None;
    }
    if let Some(pos) = chars.iter().position(|ch| *ch == '十') {
        let tens = if pos == 0 {
            1
        } else {
            digits
                .iter()
                .find(|(ch, _)| *ch == chars[pos - 1])
                .map(|(_, v)| *v)?
        };
        let ones = if pos + 1 < chars.len() {
            digits
                .iter()
                .find(|(ch, _)| *ch == chars[pos + 1])
                .map(|(_, v)| *v)?
        } else {
            0
        };
        if chars.len() > pos + 2 {
            return None;
        }
        return Some(tens * 10 + ones);
    }
    if chars.len() == 1 {
        return digits
            .iter()
            .find(|(ch, _)| *ch == chars[0])
            .map(|(_, v)| *v);
    }
    None
}

fn parse_subtitle(meta: &mut MetaInfo, text: &str, tracer: &mut Tracer) {
    if text.is_empty() {
        return;
    }
    let padded = format!(" {text} ");
    if let Some(caps) = RE_SUB_EPISODE_WORD.captures(&padded) {
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if value < 10000 {
                    if meta.begin_episode.is_none() {
                        meta.begin_episode = Some(value);
                        meta.total_episode = Some(1);
                        tracer.add("subtitle_episode", group.as_str(), "begin_episode", 0.9);
                    }
                    meta.media_type = MediaType::Tv;
                    return;
                }
            }
        }
    }
    if RE_SUB_HAS_MARKER.is_match(&padded) {
        if let Some(caps) = RE_SUB_SEASON_ALL.captures(&padded) {
            if let Some(group) = caps.get(1) {
                if let Some(total) = cn_to_i64(group.as_str()) {
                    if (1..=MAX_SEASON).contains(&total)
                        && meta.begin_season.is_none()
                        && meta.begin_episode.is_none()
                    {
                        meta.begin_season = Some(1);
                        meta.end_season = Some(total);
                        meta.media_type = MediaType::Tv;
                        tracer.add("subtitle_season_all", group.as_str(), "end_season", 0.85);
                    }
                    return;
                }
            }
        }
        if let Some(caps) = RE_SUB_SEASON.captures(&padded) {
            if let Some(group) = caps.get(1) {
                let text_value = group.as_str().to_uppercase().replace('S', "");
                let text_value = text_value.trim();
                let (begin, end) = if let Some((left, right)) = text_value.split_once('-') {
                    (
                        cn_to_i64(left.trim()),
                        Some(cn_to_i64(right.trim())).flatten(),
                    )
                } else {
                    (cn_to_i64(text_value), None)
                };
                if let Some(begin) = begin.filter(|value| *value > 0 && *value <= 100) {
                    if meta.begin_season.is_none() {
                        meta.begin_season = Some(begin);
                    }
                    if let Some(end) = end.filter(|value| *value > 0 && *value <= 100) {
                        if meta.end_season.is_none()
                            && meta.begin_season.is_some_and(|start| end > start)
                        {
                            meta.end_season = Some(end);
                        }
                    }
                    meta.media_type = MediaType::Tv;
                    tracer.add("subtitle_season", group.as_str(), "begin_season", 0.85);
                }
            }
        }
        if let Some(caps) = RE_SUB_EPISODE_BETWEEN.captures(&padded) {
            let begin = caps.get(1).and_then(|item| cn_to_i64(item.as_str()));
            let end = caps.get(2).and_then(|item| cn_to_i64(item.as_str()));
            if let Some(begin) = begin.filter(|value| *value < 10000) {
                if meta.begin_episode.is_none() {
                    meta.begin_episode = Some(begin);
                    meta.total_episode = Some(1);
                }
                if let Some(end) = end.filter(|value| *value < 10000) {
                    if meta.end_episode.is_none() {
                        if let Some(start) = meta.begin_episode {
                            if end > start {
                                meta.end_episode = Some(end);
                                meta.total_episode = Some(end - start + 1);
                            }
                        }
                    }
                }
                meta.media_type = MediaType::Tv;
                tracer.add("subtitle_episode_range", "", "begin_episode", 0.85);
                return;
            }
        }
        if let Some(caps) = RE_SUB_EPISODE.captures(&padded) {
            if let Some(group) = caps.get(1) {
                let text_value = group.as_str().to_uppercase().replace(['E', 'P'], "");
                let text_value = text_value.trim();
                let (begin, end) = if let Some((left, right)) = text_value.split_once('-') {
                    (
                        cn_to_i64(left.trim()),
                        Some(cn_to_i64(right.trim())).flatten(),
                    )
                } else {
                    (cn_to_i64(text_value), None)
                };
                if let Some(begin) = begin.filter(|value| *value > 0 && *value < 10000) {
                    if meta.begin_episode.is_none() {
                        meta.begin_episode = Some(begin);
                        meta.total_episode = Some(1);
                    }
                    if let Some(end) = end.filter(|value| *value > 0 && *value < 10000) {
                        if meta.end_episode.is_none() {
                            if let Some(start) = meta.begin_episode {
                                if end > start {
                                    meta.end_episode = Some(end);
                                    meta.total_episode = Some(end - start + 1);
                                }
                            }
                        }
                    }
                    meta.media_type = MediaType::Tv;
                    tracer.add("subtitle_episode", group.as_str(), "begin_episode", 0.85);
                    return;
                }
            }
        }
        if let Some(caps) = RE_SUB_EPISODE_ALL.captures(&padded) {
            let value = caps.get(1).or_else(|| caps.get(2));
            if let Some(group) = value {
                if let Some(total) = cn_to_i64(group.as_str()) {
                    if (1..=MAX_EPISODE).contains(&total) && meta.begin_episode.is_none() {
                        meta.total_episode = Some(total);
                        meta.media_type = MediaType::Tv;
                        tracer.add(
                            "subtitle_episode_total",
                            group.as_str(),
                            "total_episode",
                            0.85,
                        );
                    }
                    return;
                }
            }
        }
        if let Some(caps) = RE_SUB_RANGE_FIN.captures(&padded) {
            if let (Some(begin), Some(end)) = (
                caps.get(1)
                    .and_then(|item| item.as_str().parse::<i64>().ok()),
                caps.get(2)
                    .and_then(|item| item.as_str().parse::<i64>().ok()),
            ) {
                if valid_episode(begin) && valid_episode(end) && meta.begin_episode.is_none() {
                    meta.begin_episode = Some(begin);
                    if end > begin {
                        meta.end_episode = Some(end);
                        meta.total_episode = Some(end - begin + 1);
                    } else {
                        meta.total_episode = Some(1);
                    }
                    meta.media_type = MediaType::Tv;
                }
            }
        }
    } else if let Some(caps) = RE_SUB_RANGE_FIN.captures(&padded) {
        if let (Some(begin), Some(end)) = (
            caps.get(1)
                .and_then(|item| item.as_str().parse::<i64>().ok()),
            caps.get(2)
                .and_then(|item| item.as_str().parse::<i64>().ok()),
        ) {
            if valid_episode(begin) && valid_episode(end) && meta.begin_episode.is_none() {
                meta.begin_episode = Some(begin);
                if end > begin {
                    meta.end_episode = Some(end);
                    meta.total_episode = Some(end - begin + 1);
                } else {
                    meta.total_episode = Some(1);
                }
                meta.media_type = MediaType::Tv;
            }
        }
    }
}

fn match_team(title: &str) -> String {
    let trimmed = title.trim();
    let (open, close) = if trimmed.starts_with('[') {
        ('[', ']')
    } else if trimmed.starts_with('【') {
        ('【', '】')
    } else {
        ('\0', '\0')
    };
    if open != '\0' {
        if let Some(end) = trimmed[open.len_utf8()..].find(close) {
            let content = &trimmed[open.len_utf8()..open.len_utf8() + end];
            let is_group = content.contains("字幕组")
                || content.contains("字幕社")
                || content.contains("发布组")
                || content.contains("制作组")
                || content.contains("压制组")
                || (content.is_ascii()
                    && !content.contains(' ')
                    && content.len() <= 20
                    && content.chars().any(|ch| ch.is_ascii_alphabetic()));
            if is_group {
                return content.replace('&', "@");
            }
        }
    }
    if let Some(caps) = RE_TEAM_SUFFIX.captures(trimmed) {
        if let Some(group) = caps.get(1) {
            return group.as_str().to_string();
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Anime parser
// ---------------------------------------------------------------------------

fn bracket_contents(title: &str) -> Vec<String> {
    let chars = title.chars().collect::<Vec<_>>();
    let mut contents = Vec::new();
    let mut start: Option<usize> = None;
    for (index, ch) in chars.iter().enumerate() {
        if *ch == '[' {
            start = Some(index + 1);
        } else if *ch == ']' {
            if let Some(begin) = start.take() {
                if begin <= index {
                    contents.push(chars[begin..index].iter().collect::<String>());
                }
            }
        }
    }
    contents
}

fn outside_text(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for ch in title.chars() {
        if ch == '[' {
            depth += 1;
            out.push(' ');
        } else if ch == ']' {
            depth = depth.saturating_sub(1);
            out.push(' ');
        } else if depth == 0 {
            out.push(ch);
        }
    }
    out
}

fn clean_candidate(candidate: &str) -> String {
    let mut value = candidate.trim().to_string();
    value = RE_PAREN_CONTENT.replace_all(&value, " ").into_owned();
    value = RE_ANIME_CUT_DASH.replace(&value, "").into_owned();
    RE_SPACES.replace_all(value.trim(), " ").into_owned()
}

fn is_tag_like(candidate: &str) -> bool {
    let value = candidate.trim();
    if value.is_empty() {
        return true;
    }
    if RE_YEAR_TOKEN.is_match(value) || all_digits(value) {
        return true;
    }
    if value.contains("字幕组")
        || value.contains("字幕社")
        || value.contains("发布组")
        || value.contains("制作组")
        || value.contains("压制组")
        || value.contains('&')
        || value.contains('@')
    {
        return true;
    }
    for keyword in [
        "字幕", "双语", "雙語", "简体", "繁体", "简繁", "繁日", "中日", "国语", "国配", "招募",
        "片源", "翻译", "翻譯", "校对", "校對", "内封", "外挂", "中字", "简中", "内嵌",
    ] {
        if value.contains(keyword) {
            return true;
        }
    }
    for keyword in [
        "新番",
        "月番",
        "日剧",
        "美剧",
        "国漫",
        "动画",
        "动漫",
        "TV Series",
        "Animations",
        "类型:",
        "类型：",
        "Anime",
        "Movie",
        "Documentar",
    ] {
        if value.contains(keyword) {
            return true;
        }
    }
    if (value.contains("MB")
        || value.contains("GB")
        || value.contains("MiB")
        || value.contains("GiB"))
        && value.chars().any(|ch| ch.is_ascii_digit())
    {
        return true;
    }
    if RE_ANIME_BRACKET_EP.is_match(value) {
        return true;
    }
    if RE_ANIME_EP_CN.is_match(value) {
        return true;
    }
    if RE_ANIME_PIX.is_match(value) || RE_ANIME_DIM.is_match(value) || RE_ANIME_4K.is_match(value) {
        return true;
    }
    if RE_SOURCE.is_match(value) || RE_EFFECT.is_match(value) || RE_VIDEO.is_match(value) {
        return true;
    }
    // A single ASCII token without spaces is a release group or a tag, not a title.
    if value.is_ascii() && !value.contains(' ') && value.chars().any(|ch| ch.is_ascii_alphabetic())
    {
        return true;
    }
    // All words are tags/numbers (e.g. "WebRip 1080p HEVC-10bit AAC").
    let words = value.split_whitespace().collect::<Vec<_>>();
    !words.is_empty() && words.iter().all(|word| RE_ANIME_TAG_WORD.is_match(word))
}

fn anime_year(title: &str) -> String {
    let mut year = String::new();
    for token in split_tokens_anime(title) {
        if RE_YEAR_TOKEN.is_match(&token) {
            if let Ok(value) = token.parse::<i64>() {
                if (1900..2050).contains(&value) {
                    year = token;
                    break;
                }
            }
        }
    }
    year
}

fn split_tokens_anime(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '[' | ']' | '【' | '】' | '(' | ')' | '/' | '_' | '.' | ';' | '&' | '|' | '#'
            )
        {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn anime_episode(title: &str) -> (Option<i64>, Option<i64>) {
    if let Some(caps) = RE_ANIME_EP_CN.captures(title) {
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_episode(value) {
                    return (Some(value), None);
                }
            }
        }
    }
    if let Some(caps) = RE_ANIME_TV_EP.captures(title) {
        let begin = caps
            .get(1)
            .and_then(|item| item.as_str().parse::<i64>().ok())
            .filter(|value| valid_episode(*value));
        let end = caps
            .get(2)
            .and_then(|item| item.as_str().parse::<i64>().ok())
            .filter(|value| valid_episode(*value));
        if let Some(begin) = begin {
            return (Some(begin), end);
        }
    }
    if let Some(caps) = RE_ANIME_DASH_EP.captures(title) {
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_episode(value) {
                    return (Some(value), None);
                }
            }
        }
    }
    for content in bracket_contents(&title.replace('【', "[").replace('】', "]")) {
        let trimmed = content.trim();
        if let Some(caps) = RE_ANIME_BRACKET_EP.captures(trimmed) {
            let begin = caps
                .get(1)
                .and_then(|item| item.as_str().parse::<i64>().ok())
                .filter(|value| valid_episode(*value));
            let end = caps
                .get(2)
                .and_then(|item| item.as_str().parse::<i64>().ok())
                .filter(|value| valid_episode(*value));
            if let Some(begin) = begin {
                if (1900..2050).contains(&begin) || matches!(begin, 480 | 720 | 1080 | 1440 | 2160)
                {
                    continue;
                }
                return (Some(begin), end.filter(|value| *value > begin));
            }
        }
    }
    (None, None)
}

fn anime_season(title: &str) -> Option<i64> {
    if let Some(caps) = RE_ANIME_CN_SEASON.captures(title) {
        if let Some(group) = caps.get(1) {
            if let Some(value) = cn_to_i64(group.as_str()) {
                if valid_season(value) {
                    return Some(value);
                }
            }
        }
    }
    if let Some(caps) = RE_ANIME_SEASON_WORD.captures(title) {
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_season(value) {
                    return Some(value);
                }
            }
        }
    }
    if let Some(caps) = RE_ANIME_S_SEASON.captures(title) {
        if let Some(group) = caps.get(1) {
            if let Ok(value) = group.as_str().parse::<i64>() {
                if valid_season(value) {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn anime_pix(title: &str) -> String {
    if let Some(caps) = RE_ANIME_PIX.captures(title) {
        if let Some(group) = caps.get(1) {
            return group.as_str().to_lowercase();
        }
    }
    if let Some(caps) = RE_ANIME_DIM.captures(title) {
        if let Some(group) = caps.get(2) {
            return format!("{}p", group.as_str().to_lowercase());
        }
    }
    if RE_ANIME_4K.is_match(title) {
        return "2160p".to_string();
    }
    for content in bracket_contents(&title.replace('【', "[").replace('】', "]")) {
        let trimmed = content.trim();
        if matches!(trimmed, "1080" | "720" | "480" | "1440") {
            return format!("{trimmed}p");
        }
    }
    String::new()
}

fn anime_codecs(title: &str) -> (String, String) {
    let mut video = String::new();
    let mut audio = String::new();
    for token in split_tokens_anime(title) {
        let upper = token.to_ascii_uppercase();
        if video.is_empty()
            && !token.contains('-')
            && matches!(
                upper.as_str(),
                "H264" | "H265" | "X264" | "X265" | "AVC" | "HEVC" | "AV1" | "XVID" | "DIVX"
            )
        {
            video = token.clone();
        }
        if audio.is_empty()
            && matches!(
                upper.as_str(),
                "AAC"
                    | "AC3"
                    | "EAC3"
                    | "DDP"
                    | "DD"
                    | "DD+"
                    | "DTS"
                    | "DTS-HD"
                    | "TRUEHD"
                    | "ATMOS"
                    | "FLAC"
                    | "OPUS"
                    | "LPCM"
                    | "MP3"
                    | "2AUDIO"
            )
        {
            audio = token;
        }
    }
    (video, audio)
}

fn anime_names(title: &str) -> (String, String) {
    let normalized = title.replace('【', "[").replace('】', "]");
    let dash_episode = RE_ANIME_DASH_EPISODE.is_match(&normalized);
    let mut candidates = Vec::new();
    let outside = clean_candidate(&outside_text(&normalized));
    if !outside.is_empty() {
        candidates.push((outside, true));
    }
    for content in bracket_contents(&normalized) {
        let cleaned = clean_candidate(&content);
        if !cleaned.is_empty() {
            candidates.push((cleaned, false));
        }
    }
    candidates.retain(|(candidate, _)| !is_tag_like(candidate));

    let score = |candidate: &str, outside: bool| -> i32 {
        let latin = candidate.chars().any(|ch| ch.is_ascii_alphabetic());
        let chinese = contains_chinese(candidate);
        let kana = contains_kana(candidate);
        let mut value = 0;
        if latin && chinese {
            value += 100;
        } else if latin {
            value += 60;
        } else if kana {
            value += 50;
        } else if chinese {
            value += 20;
        }
        if outside {
            value += 5;
        }
        value
    };
    let best = candidates
        .iter()
        .enumerate()
        .max_by_key(|(index, (candidate, outside))| {
            (score(candidate, *outside), usize::MAX - *index)
        })
        .map(|(_, (candidate, _))| candidate.clone());
    let Some(candidate) = best else {
        return (String::new(), String::new());
    };

    let cn_season = RE_ANIME_CN_SEASON.is_match(&candidate);
    let mut cn_chunks: Vec<String> = Vec::new();
    let mut en_words: Vec<String> = Vec::new();
    let mut kana_part: Option<String> = None;

    for part in candidate.split('/') {
        let mut part = part.trim().to_string();
        if part.is_empty() {
            continue;
        }
        part = RE_ANIME_CLEAN_CN_SEASON
            .replace_all(&part, " ")
            .into_owned();
        part = RE_ANIME_CLEAN_SEASON_WORD
            .replace_all(&part, " ")
            .into_owned();
        part = RE_ANIME_CLEAN_S.replace_all(&part, " ").into_owned();
        part = RE_ANIME_CLEAN_EPISODE.replace_all(&part, " ").into_owned();
        part = part.trim().to_string();
        if part.is_empty() {
            continue;
        }
        if contains_kana(&part)
            && !contains_chinese(&part)
            && !part.chars().any(|ch| ch.is_ascii_alphabetic())
        {
            kana_part = Some(part);
            continue;
        }
        for word in part.split_whitespace() {
            let word =
                word.trim_matches(|ch: char| matches!(ch, '★' | '☆' | '·' | ':' | '：' | ','));
            if word.is_empty() {
                continue;
            }
            if contains_chinese(word) {
                if word.chars().all(|ch| "第季集话話期共".contains(ch)) {
                    continue;
                }
                cn_chunks.push(word.to_string());
            } else if RE_ANIME_TAG_WORD.is_match(word) {
                continue;
            } else {
                en_words.push(word.to_string());
            }
        }
    }

    let keep_cn = cn_season || cn_chunks.len() >= 2 || dash_episode;
    let en = if let Some(kana) = kana_part {
        kana
    } else if en_words.is_empty() {
        String::new()
    } else {
        title_case(&en_words.join(" "))
    };
    let cn = if keep_cn || en.is_empty() {
        cn_chunks.last().cloned().unwrap_or_default()
    } else {
        String::new()
    };
    (cn, en)
}

/// Parse an anime-style title with bracket-aware heuristics.
fn parse_anime(title: &str, subtitle: &str, tracer: &mut Tracer) -> MetaInfo {
    let mut meta = MetaInfo {
        media_type: MediaType::Tv,
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        ..MetaInfo::default()
    };

    let (cn, en) = anime_names(title);
    meta.cn_name = cn;
    meta.en_name = en;
    meta.year = anime_year(title);
    meta.begin_season = anime_season(title);
    let (begin_episode, end_episode) = anime_episode(title);
    meta.begin_episode = begin_episode;
    meta.end_episode = end_episode;
    meta.total_episode = match (begin_episode, end_episode) {
        (Some(begin), Some(end)) if end >= begin => Some(end - begin + 1),
        (Some(_), _) => Some(1),
        _ => Some(0),
    };
    meta.resource_pix = anime_pix(title);
    let (video, audio) = anime_codecs(title);
    meta.video_encode = video;
    meta.audio_encode = audio;
    tracer.add("anime_parser", "", "media_type", 0.8);
    if meta.year.is_empty() {
        // no year found
    } else {
        tracer.add("year", &meta.year, "year", 0.9);
    }
    if meta.begin_episode.is_some() {
        tracer.add(
            "episode",
            &meta.begin_episode.unwrap_or(0).to_string(),
            "begin_episode",
            0.9,
        );
    }
    if let Some(season) = meta.begin_season {
        tracer.add("season", &season.to_string(), "begin_season", 0.9);
    }
    meta
}

/// Parse a title (not a path) into metadata.
pub(crate) fn parse_title_internal(
    title: &str,
    subtitle: &str,
    isfile: bool,
    tracer: &mut Tracer,
) -> MetaInfo {
    let anime = is_anime_title(title);
    let mut meta = if anime {
        parse_anime(title, subtitle, tracer)
    } else {
        parse_video(title, subtitle, isfile, tracer)
    };
    // Fallback tag scan (video titles only; the anime parser deliberately
    // ignores resource tags like anitopy does).
    let scan = scan_tags(title);
    if !anime {
        if meta.resource_type.is_empty() && !scan.source.is_empty() {
            meta.resource_type = scan.source.clone();
        }
        if meta.resource_pix.is_empty() && !scan.pix.is_empty() {
            meta.resource_pix = scan.pix.clone();
        }
        if meta.video_encode.is_empty() && !scan.video.is_empty() {
            meta.video_encode = scan.video.clone();
        }
        if meta.audio_encode.is_empty() && !scan.audio.is_empty() {
            meta.audio_encode = scan.audio.clone();
        }
        if meta.resource_effect.is_empty() && !scan.effect.is_empty() {
            meta.resource_effect = scan.effect.clone();
        }
    }
    if meta.web_source.is_empty() && !scan.web_source.is_empty() {
        meta.web_source = scan.web_source.clone();
    }
    if meta.resource_team.is_empty() && anime {
        meta.resource_team = match_team(title);
    }
    meta.is_anime = anime || scan.anime_keyword;
    if meta.name.is_empty() {
        meta.name = if !meta.cn_name.is_empty() && is_all_chinese(&meta.cn_name) {
            meta.cn_name.clone()
        } else if !meta.en_name.is_empty() {
            meta.en_name.clone()
        } else {
            meta.cn_name.clone()
        };
    }
    meta.original_name = meta.name.clone();
    meta.confidence = if meta.name.is_empty() { 0.4 } else { 0.95 };
    if meta.begin_episode.is_some()
        && meta.begin_season.is_none()
        && meta.media_type == MediaType::Tv
    {
        meta.begin_season = None; // finalize defaults to S01
    }
    meta
}

#[cfg(test)]
mod static_pattern_tests {
    use super::*;

    #[test]
    fn all_static_regexes_compile() {
        let _ = &*RE_SEASON_FULL;
        let _ = &*RE_BRACKET_DOT;
        let _ = &*RE_BRACKET_RESOURCE;
        let _ = &*RE_YEAR_RANGE;
        let _ = &*RE_FILE_SIZE;
        let _ = &*RE_DATE;
        let _ = &*RE_CRC32;
        let _ = &*RE_SEASON_SUFFIX;
        let _ = &*RE_SEASON_TOKEN;
        let _ = &*RE_EPISODE_TOKEN;
        let _ = &*RE_EXPLICIT_EPISODE;
        let _ = &*RE_PART;
        let _ = &*RE_ROMAN;
        let _ = &*RE_EFFECT;
        let _ = &*RE_SOURCE;
        let _ = &*RE_RESOURCES_TYPE;
        let _ = &*RE_PIX;
        let _ = &*RE_PIX_K;
        let _ = &*RE_VIDEO;
        let _ = &*RE_AUDIO;
        let _ = &*RE_FPS;
        let _ = &*RE_NAME_NO_CHINESE;
        let _ = &*RE_NAME_MOVIE_WORDS;
        let _ = &*RE_NAME_NOSTRING;
        let _ = &*RE_SPACES;
        let _ = &*RE_TEAM_SUFFIX;
        let _ = &*RE_SUB_EPISODE_WORD;
        let _ = &*RE_SUB_SEASON_ALL;
        let _ = &*RE_SUB_SEASON;
        let _ = &*RE_SUB_EPISODE_BETWEEN;
        let _ = &*RE_SUB_EPISODE;
        let _ = &*RE_SUB_EPISODE_ALL;
        let _ = &*RE_SUB_RANGE_FIN;
        let _ = &*RE_SUB_HAS_MARKER;
        let _ = &*RE_ANIME_DASH_EPISODE;
        let _ = &*RE_ANIME_VIDEO_SEASON_EPISODE;
        let _ = &*RE_ANIME_CN_SEASON;
        let _ = &*RE_ANIME_SEASON_WORD;
        let _ = &*RE_ANIME_S_SEASON;
        let _ = &*RE_ANIME_EP_CN;
        let _ = &*RE_ANIME_TV_EP;
        let _ = &*RE_ANIME_DASH_EP;
        let _ = &*RE_ANIME_BRACKET_EP;
        let _ = &*RE_ANIME_PIX;
        let _ = &*RE_ANIME_DIM;
        let _ = &*RE_ANIME_4K;
        let _ = &*RE_ANIME_CUT_DASH;
        let _ = &*RE_PAREN_CONTENT;
        let _ = &*RE_ANIME_CLEAN_CN_SEASON;
        let _ = &*RE_ANIME_CLEAN_SEASON_WORD;
        let _ = &*RE_ANIME_CLEAN_S;
        let _ = &*RE_ANIME_CLEAN_EPISODE;
        let _ = &*RE_ANIME_TAG_WORD;
        let _ = &*RE_YEAR_TOKEN;
        let _ = &*PINYIN;
    }

    #[test]
    #[should_panic(expected = "invalid static regex")]
    fn rx_panics_with_clear_message() {
        let _ = rx("(");
    }
}
