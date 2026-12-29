//! Golden-corpus regression tests for the omni-meta recognition engine.

use std::collections::BTreeMap;

use omni_meta::{CustomWordRules, MetaInfo, recognize_path, recognize_title};
use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/metainfo_golden_cases.json");

fn cases() -> Vec<Value> {
    let root: Value = serde_json::from_str(FIXTURE).expect("fixture must be valid JSON");
    root["cases"].as_array().expect("cases array").clone()
}

fn words(case: &Value) -> Vec<String> {
    case["input"]["custom_words"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn recognize(case: &Value) -> MetaInfo {
    let rules = CustomWordRules::compile(&words(case));
    if case["is_path"].as_bool().unwrap_or(false) {
        recognize_path(case["input"]["path"].as_str().unwrap_or(""), &rules)
    } else {
        recognize_title(
            case["input"]["title"].as_str().unwrap_or(""),
            case["input"]["subtitle"].as_str().unwrap_or(""),
            &rules,
        )
    }
}

fn field_value(meta: &MetaInfo, field: &str) -> Value {
    match field {
        "type" => Value::String(meta.media_type.to_string()),
        "cn_name" => Value::String(meta.cn_name.clone()),
        "en_name" => Value::String(meta.en_name.clone()),
        "name" => Value::String(meta.name.clone()),
        "year" => Value::String(meta.year.clone()),
        "part" => Value::String(meta.part.clone()),
        "season" => Value::String(meta.season.clone()),
        "episode" => Value::String(meta.episode.clone()),
        "restype" => Value::String(meta.resource_type.clone()),
        "content_variant" => Value::String(String::new()),
        "resource_type" => Value::String(meta.resource_type.clone()),
        "pix" => Value::String(meta.resource_pix.clone()),
        "video_codec" => Value::String(meta.video_encode.clone()),
        "audio_codec" => Value::String(meta.audio_encode.clone()),
        "fps" => meta.fps.map_or(Value::Null, Value::from),
        "media_source" => meta.media_source.clone().map_or(Value::Null, Value::String),
        "media_id" => meta.media_id.clone().map_or(Value::Null, Value::String),
        _ => Value::Null,
    }
}

fn check_core(expected: &Value, meta: &MetaInfo) -> (usize, usize, Vec<String>) {
    let mut asserted = 0usize;
    let mut matched = 0usize;
    let mut misses = Vec::new();
    for field in [
        "type",
        "cn_name",
        "en_name",
        "name",
        "year",
        "season",
        "episode",
        "part",
        "restype",
        "pix",
        "video_codec",
        "audio_codec",
        "fps",
        "media_source",
        "media_id",
    ] {
        if let Some(want) = expected.get(field) {
            asserted += 1;
            let got = field_value(meta, field);
            if got == *want {
                matched += 1;
            } else {
                misses.push(format!("{field}: expected {want:?}, got {got:?}"));
            }
        }
    }
    (asserted, matched, misses)
}

#[test]
fn golden_titles_core_field_accuracy() {
    let mut per_field: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut asserted = 0usize;
    let mut matched = 0usize;
    let mut case_failures = Vec::new();
    for case in cases() {
        let id = case["id"].as_str().unwrap_or("");
        if !id.starts_with("titles-") {
            continue;
        }
        let meta = recognize(&case);
        let (case_asserted, case_matched, misses) = check_core(&case["expected"], &meta);
        asserted += case_asserted;
        matched += case_matched;
        for field in [
            "type",
            "cn_name",
            "en_name",
            "name",
            "year",
            "part",
            "season",
            "episode",
            "restype",
            "pix",
            "video_codec",
            "audio_codec",
            "fps",
        ] {
            let Some(want) = case["expected"].get(field) else {
                continue;
            };
            let entry = per_field.entry(field).or_insert((0, 0));
            entry.0 += 1;
            if field_value(&meta, field) == *want {
                entry.1 += 1;
            }
        }
        if !misses.is_empty() {
            case_failures.push(format!("{id}: {}", misses.join("; ")));
        }
    }
    println!(
        "== golden titles core accuracy: {matched}/{asserted} = {:.2}% ==",
        matched as f64 / asserted as f64 * 100.0
    );
    for (field, (total, ok)) in &per_field {
        println!(
            "{field:>14}: {ok}/{total} = {:.2}%",
            *ok as f64 / *total as f64 * 100.0
        );
    }
    for failure in &case_failures {
        println!("MISS {failure}");
    }
    assert!(
        asserted >= 800,
        "unexpectedly few asserted fields: {asserted}"
    );
    let accuracy = matched as f64 / asserted as f64;
    assert_eq!(
        matched,
        asserted,
        "golden titles core fields must match exactly (got {:.2}%)",
        accuracy * 100.0
    );
    assert_eq!(accuracy, 1.0);
}

fn tag_field_value(meta: &MetaInfo, field: &str) -> Value {
    match field {
        "name" => Value::String(meta.name.clone()),
        "year" => Value::String(meta.year.clone()),
        "type" => Value::String(meta.media_type.to_string()),
        "begin_season" => meta.begin_season.map_or(Value::Null, Value::from),
        "begin_episode" => meta.begin_episode.map_or(Value::Null, Value::from),
        "season_episode" => Value::String(meta.season_episode.clone()),
        "episode" => Value::String(meta.episode.clone()),
        "season" => Value::String(meta.season.clone()),
        "pix" => Value::String(meta.resource_pix.clone()),
        "resource_type" => Value::String(meta.resource_type.clone()),
        "resource_effect" => Value::String(meta.resource_effect.clone()),
        "video_codec" => Value::String(meta.video_encode.clone()),
        "audio_codec" => Value::String(meta.audio_encode.clone()),
        "is_anime" => Value::Bool(meta.is_anime),
        "fps" => meta.fps.map_or(Value::Null, Value::from),
        _ => Value::Null,
    }
}

#[test]
fn golden_tags_cases() {
    let mut asserted = 0usize;
    let mut matched = 0usize;
    let mut misses = Vec::new();
    for case in cases() {
        let id = case["id"].as_str().unwrap_or("");
        if !id.starts_with("tags-") {
            continue;
        }
        let meta = recognize(&case);
        for (field, want) in case["expected"].as_object().expect("expected object") {
            let got = tag_field_value(&meta, field);
            asserted += 1;
            if got == *want {
                matched += 1;
            } else {
                misses.push(format!("{id} {field}: expected {want:?}, got {got:?}"));
            }
        }
    }
    println!("== golden tags: {matched}/{asserted} ==");
    for miss in &misses {
        println!("TAG MISS {miss}");
    }
    assert!(asserted > 100);
    assert_eq!(
        matched,
        asserted,
        "golden tags fields must match exactly (got {:.2}%)",
        matched as f64 / asserted as f64 * 100.0
    );
}
