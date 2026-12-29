//! Regression tests for paths, custom words, traces, malformed input and
//! ReDoS resistance.

use std::time::{Duration, Instant};

use omni_core::MediaType;
use omni_meta::{
    CustomWordRules, MAX_LIST_ENTRIES, recognize_path, recognize_path_with_trace, recognize_title,
    recognize_title_with_trace,
};

fn empty() -> CustomWordRules {
    CustomWordRules::empty()
}

fn rules(words: &[&str]) -> CustomWordRules {
    let owned = words
        .iter()
        .map(|word| (*word).to_string())
        .collect::<Vec<_>>();
    CustomWordRules::compile(&owned)
}

#[test]
fn path_merges_parent_season_year_and_ids() {
    let meta = recognize_path("/tv/Show (2021)/Season 5 (2026)/", &empty());
    assert_eq!(meta.en_name, "Show");
    assert_eq!(meta.year, "2021");
    assert_eq!(meta.season, "S05");
    assert_eq!(meta.media_type, MediaType::Tv);

    let meta = recognize_path("/volume1/电视剧/西部世界 第二季 (2016)/5.mkv", &empty());
    assert_eq!(meta.cn_name, "西部世界");
    assert_eq!(meta.year, "2016");
    assert_eq!(meta.season, "S02");
    assert_eq!(meta.episode, "E05");
    assert_eq!(meta.media_type, MediaType::Tv);

    let meta = recognize_path(
        "/movies/Breaking Bad (2008) [tmdb=1396]/Season 2/",
        &empty(),
    );
    assert_eq!(meta.en_name, "Breaking Bad");
    assert_eq!(meta.year, "2008");
    assert_eq!(meta.season, "S02");
    assert_eq!(meta.media_source.as_deref(), Some("tmdb"));
    assert_eq!(meta.media_id.as_deref(), Some("1396"));

    let meta = recognize_path("/movies/Breaking Bad (2008) [tmdb=1396]/S2", &empty());
    assert_eq!(meta.season, "S02");
    assert_eq!(meta.media_id.as_deref(), Some("1396"));
}

#[test]
fn path_supports_windows_separators_bangumi_and_anilist() {
    let meta = recognize_path(
        r"C:\media\Inception (2010) [tmdbid-27205]\Inception.2010.1080p.mkv",
        &empty(),
    );
    assert_eq!(meta.en_name, "Inception");
    assert_eq!(meta.year, "2010");
    assert_eq!(meta.resource_pix, "1080p");
    assert_eq!(meta.media_id.as_deref(), Some("27205"));

    let meta = recognize_path(
        "/tv/Show (2021) [bangumi=123]/Season 1/Show.S01E01.mkv",
        &empty(),
    );
    assert_eq!(meta.media_source.as_deref(), Some("bangumi"));
    assert_eq!(meta.media_id.as_deref(), Some("123"));

    let meta = recognize_path(
        "/tv/Show (2021) {anilist=456}/Season 1/Show.S01E01.mkv",
        &empty(),
    );
    assert_eq!(meta.media_source.as_deref(), Some("anilist"));
    assert_eq!(meta.media_id.as_deref(), Some("456"));
}

#[test]
fn path_handles_audio_extensions_and_file_names() {
    let meta = recognize_path("/music/周杰伦 - 晴天.flac", &empty());
    assert_eq!(meta.media_type, MediaType::Music);

    let meta = recognize_path("/movies/Movie (2024)/movie.mkv", &empty());
    assert_eq!(meta.en_name, "Movie");
    assert_eq!(meta.year, "2024");
    assert_eq!(meta.episode, "");

    let meta = recognize_path(
        "/movies/The Vampire Diaries (2009) [tmdbid=18165]/The.Vampire.Diaries.S01E01.1080p.mkv",
        &empty(),
    );
    assert_eq!(meta.en_name, "The Vampire Diaries");
    assert_eq!(meta.season_episode, "S01 E01");
    assert_eq!(meta.media_id.as_deref(), Some("18165"));
}

#[test]
fn media_type_distinguishes_movie_tv_music_and_unknown() {
    let movie = recognize_title(
        "The Long Season 2017 2160p WEB-DL H265 120FPS AAC-XXX",
        "",
        &empty(),
    );
    assert_eq!(movie.media_type, MediaType::Movie);

    let tv = recognize_title(
        "Breaking.Bad.S01E01.2008.1080p.WEB-DL.H264.AAC",
        "",
        &empty(),
    );
    assert_eq!(tv.media_type, MediaType::Tv);

    let music = recognize_title("周杰伦 - 晴天.flac", "", &empty());
    assert_eq!(music.media_type, MediaType::Music);

    let movie_path = recognize_path(
        "/movies/Inception (2010)/Inception.2010.1080p.mkv",
        &empty(),
    );
    assert_eq!(movie_path.media_type, MediaType::Movie);

    let movie_from_parent = recognize_path("/movies/Inception (2010)/1080p.mkv", &empty());
    assert_eq!(movie_from_parent.media_type, MediaType::Movie);

    let empty_title = recognize_title("", "", &empty());
    assert_eq!(empty_title.media_type, MediaType::Unknown);
    let empty_path = recognize_path("", &empty());
    assert_eq!(empty_path.media_type, MediaType::Unknown);
}

#[test]
fn custom_word_replace_block_offset_and_combined() {
    let meta = recognize_title(
        "Old Show S01E01 2022 1080p WEB-DL H264 AAC",
        "",
        &rules(&["Old Show => New Show"]),
    );
    assert_eq!(meta.en_name, "New Show");
    assert_eq!(meta.original_name, "Old Show");
    assert_eq!(meta.apply_words, vec!["Old Show => New Show".to_string()]);

    let meta = recognize_title(
        "【广告】某剧 S01E01 2022 1080p WEB-DL H264 AAC",
        "",
        &rules(&["【广告】"]),
    );
    assert_eq!(meta.cn_name, "某剧");
    assert_eq!(meta.apply_words, vec!["【广告】".to_string()]);

    let meta = recognize_title("某剧 第03集", "", &rules(&["第 <> 集 >> EP+1"]));
    assert_eq!(meta.episode, "E04");
    assert_eq!(meta.apply_words, vec!["第 <> 集 >> EP+1".to_string()]);

    let meta = recognize_title(
        "Show S01E05 2022 1080p WEB-DL H264 AAC",
        "",
        &rules(&["S01E <> 2022 >> EP-1"]),
    );
    assert_eq!(meta.episode, "E04");

    let meta = recognize_title(
        "Show S02E50 2022 1080p WEB-DL H264 AAC",
        "",
        &rules(&[r"(?i)S02E <> (?=[\W_]) >> EP-40"]),
    );
    assert_eq!(meta.season, "S02");
    assert_eq!(meta.episode, "E10");

    let meta = recognize_title(
        "旧名 第03集",
        "",
        &rules(&["旧名 => 新名 && 第 <> 集 >> EP+1"]),
    );
    assert_eq!(meta.cn_name, "新名");
    assert_eq!(meta.episode, "E04");
    assert_eq!(
        meta.apply_words,
        vec!["旧名 => 新名 && 第 <> 集 >> EP+1".to_string()]
    );
}

#[test]
fn custom_word_combined_backref_and_arithmetic_offset() {
    let rule = r"Ha.Ha.Ha.Ha.Ha.2026.S06E([0-1][0-9]).Part1 => 哈哈哈哈哈 (2020){[tmdbid=112732;type=tv]} S06E\1.Part1 && S06 <> .Part1 >> 2*EP-1";
    let meta = recognize_title(
        "Ha.Ha.Ha.Ha.Ha.2026.S06E03.Part1.1080p.WEB-DL.H264.AAC",
        "",
        &rules(&[rule]),
    );
    assert_eq!(meta.cn_name, "哈哈哈哈哈");
    assert_eq!(meta.year, "2020");
    assert_eq!(meta.season, "S06");
    assert_eq!(meta.episode, "E05");
    assert_eq!(meta.apply_words, vec![rule.to_string()]);
}

#[test]
fn custom_word_combined_offsets_subtitle_cross_field() {
    let rule = "BLEACH 2023 S04 => BLEACH 2004 S02 && S02 <> 1080p >> EP+40";
    let meta = recognize_title(
        "BLEACH 2023 S04 1080p Disney+ WEB-DL H264 AAC",
        "死神 第四季 第8集",
        &rules(&[rule]),
    );
    assert_eq!(meta.year, "2004");
    assert_eq!(meta.season, "S02");
    assert_eq!(meta.episode, "E48");
    assert_eq!(meta.subtitle, "死神 第四季 第48集");
    assert_eq!(meta.apply_words, vec![rule.to_string()]);
}

#[test]
fn invalid_rules_are_skipped_safely() {
    let meta = recognize_title(
        "Show S01E03 2022 1080p WEB-DL H264 AAC",
        "",
        &rules(&["([unclosed => x", "Show => New Show && S01E <> 2022 >> 2EP"]),
    );
    assert_eq!(meta.en_name, "New Show");
    assert_eq!(meta.episode, "E03");
    assert!(meta.apply_words.is_empty());

    let compiled = rules(&["((( => bad", "[] => x", "foo <> bar >> EP+1"]);
    let _ = compiled.apply("arbitrary title", "arbitrary subtitle");
}

#[test]
fn trace_records_fields_and_is_optional() {
    let plain = recognize_title("Show S01E01 2022 1080p WEB-DL H265 AAC", "", &empty());
    assert!(plain.trace.is_none());

    let traced = recognize_title_with_trace("Show S01E01 2022 1080p WEB-DL H265 AAC", "", &empty());
    let Some(trace) = traced.trace.as_ref() else {
        panic!("trace must be present");
    };
    assert!(!trace.is_empty());
    let fields = trace
        .entries
        .iter()
        .map(|entry| entry.field.as_str())
        .collect::<Vec<_>>();
    for expected in [
        "year",
        "begin_season",
        "begin_episode",
        "resource_pix",
        "video_encode",
        "audio_encode",
    ] {
        assert!(fields.contains(&expected), "missing trace field {expected}");
    }
    assert!(trace.entries.iter().all(|entry| entry.confidence > 0.0));

    let path_trace = recognize_path_with_trace(
        "/movies/Show (2021) [tmdbid=9]/Show.S01E01.1080p.mkv",
        &empty(),
    );
    let Some(trace) = path_trace.trace.as_ref() else {
        panic!("path trace must be present");
    };
    assert!(trace.entries.iter().any(|entry| entry.field == "media_id"));
}

#[test]
fn malformed_input_never_panics_and_lists_are_bounded() {
    let inputs = [
        "",
        " ",
        ".",
        "..",
        "/",
        r"C:\",
        "【",
        "[[[[[[[[[[",
        "))))",
        "第季",
        "S01E01",
        "Season",
        "🍿🎬",
        "日本語のタイトル 第3話",
        "\u{0}\u{1}",
    ];
    for input in inputs {
        let _ = recognize_title(input, input, &empty());
        let _ = recognize_path(input, &empty());
    }

    let meta = recognize_title("Show S01E01-E9999 2022 1080p", "", &empty());
    assert_eq!(meta.begin_episode, Some(1));
    assert_eq!(meta.end_episode, Some(9999));
    assert_eq!(meta.episode_list.len(), MAX_LIST_ENTRIES);

    let meta = recognize_title("Show S01-S999 2022 1080p", "", &empty());
    assert_eq!(meta.begin_season, Some(1));
    assert_eq!(meta.end_season, Some(999));
    assert_eq!(meta.season_list.len(), 999);
    assert!(meta.season_list.len() <= MAX_LIST_ENTRIES);
}

#[test]
fn pathological_inputs_stay_linear() {
    let start = Instant::now();
    let long_a = "a".repeat(120_000);
    let long_words = "a.".repeat(60_000);
    let long_episodes = "S01E01 ".repeat(30_000);
    let long_brackets = "[".repeat(120_000);
    for input in [&long_a, &long_words, &long_episodes, &long_brackets] {
        let _ = recognize_title(input, input, &empty());
        let _ = recognize_path(input, &empty());
    }
    let regex_rules = rules(&["(a+)+$ => x"]);
    let _ = regex_rules.apply(&long_a, &long_a);
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "pathological input took {:?}",
        start.elapsed()
    );
}

#[test]
fn compiled_rule_cache_is_bounded_and_reusable() {
    let mut last = None;
    for index in 0..80 {
        let words = vec![format!("Word{index} => Replacement{index}")];
        let compiled = CustomWordRules::compile_cached(&words);
        let (title, _, applied) = compiled.apply(&format!("Word{index} S01E01"), "");
        assert_eq!(title, format!("Replacement{index} S01E01"));
        assert_eq!(applied.len(), 1);
        if index == 79 {
            last = Some(compiled);
        }
    }
    let Some(cached) = last else {
        panic!("last compiled set must exist");
    };
    let again = CustomWordRules::compile_cached(&["Word79 => Replacement79".to_string()]);
    assert!(std::sync::Arc::ptr_eq(&cached, &again));
}

#[test]
fn serde_contract_uses_type_alias_and_defaults() {
    let meta = recognize_title("Show S01E01 2022 1080p WEB-DL H265 AAC", "", &empty());
    let value = serde_json::to_value(&meta).expect("meta serializes");
    assert!(value.get("type").is_some(), "JSON must expose `type`");
    assert!(value.get("media_type").is_none());
    assert_eq!(value["type"], "tv");
    assert!(value.get("restype").is_none());
    assert!(value.get("content_variant").is_none());
    assert!(value.get("trace").is_none());
    assert!(
        !value["resource_type"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );

    let from_type: omni_meta::MetaInfo =
        serde_json::from_value(serde_json::json!({"type": "movie", "year": "2024"}))
            .expect("deserialize via type");
    assert_eq!(from_type.media_type, MediaType::Movie);
    assert_eq!(from_type.year, "2024");
    assert_eq!(from_type.begin_episode, None);

    let from_alias: omni_meta::MetaInfo =
        serde_json::from_value(serde_json::json!({"media_type": "tv"})).expect("alias");
    assert_eq!(from_alias.media_type, MediaType::Tv);

    let rejected =
        serde_json::from_value::<omni_meta::MetaInfo>(serde_json::json!({"type": "电视剧"}));
    assert!(
        rejected.is_err(),
        "wire JSON only accepts canonical English media types"
    );
    assert_eq!(MediaType::parse_input("电视剧"), Some(MediaType::Tv));

    let default = omni_meta::MetaInfo::default();
    assert_eq!(default, omni_meta::MetaInfo::default());
    assert_eq!(default.media_type, MediaType::Unknown);
    assert!(!format!("{meta}").is_empty());
}

#[test]
fn anime_recognition_regressions() {
    let anime = recognize_title(
        "[桜都字幕组] 异世界归来的舅舅 / Isekai Ojisan [01][1080p][简体内嵌]",
        "",
        &empty(),
    );
    assert!(
        anime.is_anime,
        "fansub anime title must be recognized as anime"
    );
    assert_eq!(anime.en_name, "Isekai Ojisan");
    assert_eq!(anime.season, "S01");
    assert_eq!(anime.episode, "E01");
    assert_eq!(anime.resource_pix, "1080p");
    assert_eq!(anime.media_type, MediaType::Tv);

    let second_season = recognize_title(
        "[云歌字幕组][7月新番][欢迎来到实力至上主义的教室 第二季][01][X264 10bit][1080p][简体中文].mp4",
        "",
        &empty(),
    );
    assert!(
        second_season.is_anime,
        "new-season fansub title must be anime"
    );
    assert_eq!(second_season.cn_name, "欢迎来到实力至上主义的教室");
    assert_eq!(second_season.season, "S02");
    assert_eq!(second_season.episode, "E01");
    assert_eq!(second_season.video_encode, "X264");

    let live_action = recognize_title(
        "Breaking.Bad.S01E01.2008.1080p.WEB-DL.H264.AAC",
        "",
        &empty(),
    );
    assert!(
        !live_action.is_anime,
        "ordinary live-action TV is not anime"
    );
    assert_eq!(live_action.media_type, MediaType::Tv);
    assert_eq!(live_action.season, "S01");
    assert_eq!(live_action.episode, "E01");
}

#[test]
fn custom_word_budget_stops_amplification() {
    let words = vec!["a => aaaaaaaaaaaaaaaaaaaa".to_string(); 8];
    let compiled = CustomWordRules::compile(&words);
    assert_eq!(compiled.len(), 8);
    let start = Instant::now();
    let (title, subtitle, applied) = compiled.apply("a", "");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(
        title.len() + subtitle.len() <= 32_768,
        "hard budget exceeded"
    );
    assert!(
        title.len() <= 8192,
        "minimum budget should cap a one-byte input"
    );
    assert!(!applied.is_empty());

    let huge = "a".repeat(200_000);
    let (title, subtitle, _) = compiled.apply(&huge, &huge);
    assert!(title.len() + subtitle.len() <= 32_768);
}

#[test]
fn custom_word_empty_match_patterns_are_rejected() {
    for rule in ["x* => yyyyyyyyyyyyyyyyyyyyy", ".* => yyyyy", ".*", "x*"] {
        let compiled = rules(&[rule]);
        assert_eq!(compiled.len(), 0, "rule {rule:?} must be rejected");
        let (title, _, applied) = compiled.apply("some x title", "");
        assert_eq!(title, "some x title");
        assert!(applied.is_empty());
    }
}

#[test]
fn custom_word_rule_count_and_length_are_bounded() {
    let words = (0..200)
        .map(|index| format!("w{index:03} => r{index:03}"))
        .collect::<Vec<_>>();
    let compiled = CustomWordRules::compile(&words);
    assert_eq!(compiled.len(), 128);
    let title = (0..200)
        .map(|index| format!("w{index:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    let (replaced, _, applied) = compiled.apply(&title, "");
    assert_eq!(applied.len(), 128);
    assert!(replaced.contains("r127"));
    assert!(!replaced.contains("r128"));
    assert!(replaced.contains("w199"));

    let oversized = format!("{} => b", "a".repeat(510));
    assert!(oversized.len() > 512);
    let compiled = rules(&[oversized.as_str()]);
    assert_eq!(compiled.len(), 0);
    let (title, _, applied) = compiled.apply("aaaa", "");
    assert_eq!(title, "aaaa");
    assert!(applied.is_empty());
}

#[test]
fn alternating_long_pattern_stays_bounded_and_fast() {
    let compiled = rules(&["(?:.*b|a) => x"]);
    let start = Instant::now();
    let with_b = format!("{}b", "a".repeat(100_000));
    let (title, _, _) = compiled.apply(&with_b, "");
    assert!(title.len() <= 32_768);
    let only_a = "a".repeat(100_000);
    let (title, _, applied) = compiled.apply(&only_a, "");
    assert!(title.len() <= 32_768);
    assert!(!applied.is_empty());
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "long alternating pattern took {:?}",
        start.elapsed()
    );
}

#[test]
fn dolby_vision_is_effect_not_roman_numeral() {
    let meta = recognize_title("Movie DV 2024 1080p", "", &empty());
    assert_eq!(meta.en_name, "Movie");
    assert_eq!(meta.resource_effect, "DV");
    assert_eq!(meta.year, "2024");
    assert_eq!(meta.resource_pix, "1080p");
}

#[test]
fn single_token_roman_numeral_is_flushed() {
    let meta = recognize_title("II", "", &empty());
    assert_eq!(meta.en_name, "Ii");
    assert_eq!(meta.year, "");
}

#[test]
fn roman_numerals_are_preserved() {
    let meta = recognize_title("教父 II 1972 1080p", "", &empty());
    assert_eq!(meta.cn_name, "教父 II");
    assert_eq!(meta.year, "1972");
    assert_eq!(meta.episode, "");

    let meta = recognize_title("教父 III 1972 1080p", "", &empty());
    assert_eq!(meta.cn_name, "教父 III");
    assert_eq!(meta.year, "1972");

    let meta = recognize_title("Rocky IV 1985 1080p", "", &empty());
    assert_eq!(meta.en_name, "Rocky Iv");
    assert_eq!(meta.year, "1985");
}

#[test]
fn reverse_ranges_are_never_negative_or_reversed() {
    let meta = recognize_title("Show S01 2022 1080p", "第10-1集", &empty());
    assert_eq!(meta.begin_episode, Some(10));
    assert!(meta.end_episode.is_none());
    assert_eq!(meta.episode, "E10");
    assert!(meta.total_episode.unwrap_or(0) >= 0);
    assert!(!meta.episode.contains("-E01"));

    let meta = recognize_title("[字幕组][某番剧][10-1][1080p]", "", &empty());
    assert_eq!(meta.begin_episode, Some(10));
    assert!(meta.end_episode.is_none());
    assert_eq!(meta.episode, "E10");
    assert!(meta.total_episode.unwrap_or(0) >= 0);

    let meta = recognize_title("Show 2022 1080p", "第10-1季", &empty());
    assert_eq!(meta.begin_season, Some(10));
    assert!(meta.end_season.is_none());
    assert_eq!(meta.season, "S10");
    assert!(meta.total_episode.unwrap_or(0) >= 0);

    let meta = recognize_title("Show S01E10-E01 2022 1080p", "", &empty());
    assert_eq!(meta.begin_episode, Some(10));
    assert!(meta.end_episode.is_none());
    assert_eq!(meta.episode, "E10");
}

#[test]
fn exploding_custom_word_regex_is_rejected_quickly() {
    let started = Instant::now();
    let compiled = rules(&["((?:a?){100000})b => x"]);
    assert!(
        compiled.is_empty(),
        "exploding NFA rule must be rejected instead of compiled"
    );
    let owned = vec!["((?:a?){100000})b => x".to_string()];
    assert!(
        CustomWordRules::try_compile(&owned).is_err(),
        "strict compile must surface a clear validation error"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "exploding regex rejection took too long: {elapsed:?}"
    );
    let legit = rules(&["测试词 => 替换词"]);
    assert_eq!(legit.len(), 1, "legitimate rules must still compile");
    let (title, _subtitle, applied) = legit.apply("测试词 1080p", "");
    assert_eq!(title, "替换词 1080p");
    assert_eq!(applied.len(), 1);
}

#[test]
fn extreme_season_and_episode_numbers_do_not_panic_or_overflow() {
    let meta = recognize_title("第9223372036854775807季", "", &empty());
    assert!(
        meta.season_list.len() <= MAX_LIST_ENTRIES,
        "season list must stay bounded"
    );
    assert!(meta.season_list.iter().all(|season| *season <= 10_000));
    assert_eq!(meta.begin_season, None);

    let meta = recognize_title("全共9223372036854775807季", "", &empty());
    assert!(meta.season_list.len() <= MAX_LIST_ENTRIES);
    assert_eq!(meta.end_season, None);

    let meta = recognize_title("Show S01-S999999 第9999999999999999999集", "", &empty());
    assert!(meta.season_list.len() <= MAX_LIST_ENTRIES);
    assert!(meta.episode_list.len() <= MAX_LIST_ENTRIES);
    assert!(meta.episode_list.iter().all(|episode| *episode <= 100_000));
    assert!(
        meta.season_list.iter().all(|season| *season <= 10_000),
        "season values must be capped at 10000"
    );
}
