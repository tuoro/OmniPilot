//! 校验上游媒体识别黄金样本的格式、类型、来源与完整性。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

const FIXTURE: &str = include_str!("fixtures/upstream_metainfo_cases.json");

fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    input: CaseInput,
    is_path: bool,
    expected: ExpectedFields,
    source: String,
    #[serde(default)]
    entry: EntryKind,
    options: CaseOptions,
    #[serde(default)]
    forbidden_fields: Vec<String>,
    #[serde(default)]
    forbidden_title_substrings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureFile {
    runtime_profiles: BTreeMap<String, RuntimeConfig>,
    cases: Vec<Case>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseInput {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    custom_words: Option<Vec<String>>,
    #[serde(default)]
    original_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseOptions {
    runtime_profile: String,
    #[serde(default)]
    global_custom_words: Option<Vec<String>>,
    #[serde(default)]
    mtype: Option<String>,
    #[serde(default)]
    isfile: Option<bool>,
    #[serde(default)]
    content_variant_rules: Option<Vec<String>>,
    #[serde(default)]
    custom_words: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    media_season: Option<Option<i64>>,
    #[serde(default)]
    web_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeConfig {
    media_extensions: Vec<String>,
    audio_extensions: Vec<String>,
    accelerator: Accelerator,
    api_media_extensions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Accelerator {
    None,
    Rust,
    Fake,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryKind {
    #[default]
    Metainfo,
    Torrent,
    Subtitle,
    Snapshot,
    Endpoint,
    FindMetainfo,
    Metavideo,
    IsAnime,
    ContentVariant,
    WordsMatcher,
}

macro_rules! expected_fields {
    ($($field:ident: $ty:ty),+ $(,)?) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct ExpectedFields {
            $(
                #[serde(default, deserialize_with = "deserialize_double_option")]
                $field: Option<Option<$ty>>,
            )+
        }

        impl ExpectedFields {
            fn has_any_assertion(&self) -> bool {
                false $(|| self.$field.is_some())+
            }
        }
    };
}

expected_fields! {
    apply_words: Vec<String>,
    artists: Vec<String>,
    audio_codec: String,
    audio_format: String,
    begin_episode: i64,
    begin_season: i64,
    cn_name: String,
    cn_name_contains: String,
    cn_name_nonempty: bool,
    cn_name_not_contains: String,
    cn_name_not_equals: String,
    content_variant: String,
    content_variant_key: String,
    en_name: String,
    end_episode: i64,
    end_season: i64,
    episode: String,
    episode_group: String,
    episode_list: Vec<i64>,
    fps: i64,
    is_anime: bool,
    kind: String,
    media_id: String,
    media_source: String,
    name: String,
    name_nonempty: bool,
    org_string: String,
    original_name: String,
    parsed_title: String,
    parsed_title_stripped: String,
    part: String,
    pix: String,
    resource_effect: String,
    resource_team: String,
    resource_term_contains: String,
    resource_type: String,
    restype: String,
    restype_startswith: String,
    season: String,
    season_episode: String,
    season_list: Vec<i64>,
    subtitle: String,
    title: String,
    total_episode: i64,
    r#type: String,
    video_bit: String,
    video_codec: String,
    web_source: String,
    year: String,
}

#[derive(PartialEq, Eq, Hash)]
struct CaseKey<'a> {
    entry: EntryKind,
    input: &'a CaseInput,
    is_path: bool,
    options: &'a CaseOptions,
    runtime_config: &'a RuntimeConfig,
    expected: &'a ExpectedFields,
    forbidden_fields: &'a [String],
    forbidden_title_substrings: &'a [String],
}

fn fixture_file() -> FixtureFile {
    serde_json::from_str(FIXTURE)
        .expect("fixture must be a valid JSON object with runtime_profiles and cases")
}

fn fixture_cases() -> Vec<Case> {
    fixture_file().cases
}

fn parse_id(id: &str) -> Result<(&str, u32), String> {
    let (prefix, number) = id
        .rsplit_once('-')
        .ok_or_else(|| format!("case id {id} must be <prefix>-<4 digits>"))?;
    if prefix.is_empty() || !prefix.chars().all(|ch| ch.is_ascii_lowercase()) {
        return Err(format!("case id {id} has an invalid prefix"));
    }
    if number.len() != 4 || !number.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(format!("case id {id} must end with four digits"));
    }
    let value = number
        .parse::<u32>()
        .map_err(|error| format!("case id {id} has an invalid number: {error}"))?;
    if value == 0 {
        return Err(format!("case id {id} must start at 0001"));
    }
    Ok((prefix, value))
}

fn validate_source(source: &str) -> Result<(), String> {
    let (file, tail) = source
        .split_once("::")
        .ok_or_else(|| format!("source {source} must be <file>::<test>"))?;
    if !file.starts_with("tests/") || !file.ends_with(".py") || file.contains("..") {
        return Err(format!("source {source} must point to tests/**.py"));
    }
    let (function, suffix) = match tail.split_once('[') {
        Some((function, rest)) => {
            let parameter = rest
                .strip_suffix(']')
                .ok_or_else(|| format!("source {source} has a malformed parameter suffix"))?;
            if parameter.is_empty() || parameter.contains('[') || parameter.contains(']') {
                return Err(format!("source {source} has a malformed parameter suffix"));
            }
            (function, Some(parameter))
        }
        None => (tail, None),
    };
    if function.is_empty()
        || !function
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(format!("source {source} has an invalid function name"));
    }
    if file == "tests/fixtures/recognition/titles.py" {
        if function != "meta_cases" {
            return Err(format!(
                "source {source} must use meta_cases[i] for titles.py"
            ));
        }
        let parameter =
            suffix.ok_or_else(|| format!("source {source} must include meta_cases[i]"))?;
        if !parameter.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(format!("source {source} meta_cases index must be digits"));
        }
        return Ok(());
    }
    if !function.starts_with("test_") {
        return Err(format!("source {source} must reference a test_ function"));
    }
    Ok(())
}

fn validate_nonempty_strings(label: &str, values: &[String]) -> Result<(), String> {
    for value in values {
        if value.trim().is_empty() {
            return Err(format!("{label} must not contain empty strings"));
        }
    }
    Ok(())
}

fn validate_extensions(label: &str, extensions: &[String]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for extension in extensions {
        if extension.len() < 2 || !extension.starts_with('.') {
            return Err(format!("{label} contains invalid extension {extension:?}"));
        }
        if !seen.insert(extension.as_str()) {
            return Err(format!(
                "{label} contains duplicate extension {extension:?}"
            ));
        }
    }
    Ok(())
}

fn validate_runtime(
    case: &Case,
    profile_name: &str,
    runtime: &RuntimeConfig,
) -> Result<(), String> {
    validate_extensions(
        &format!("runtime_profiles.{profile_name}.media_extensions"),
        &runtime.media_extensions,
    )?;
    validate_extensions(
        &format!("runtime_profiles.{profile_name}.audio_extensions"),
        &runtime.audio_extensions,
    )?;
    validate_extensions(
        &format!("runtime_profiles.{profile_name}.api_media_extensions"),
        &runtime.api_media_extensions,
    )?;
    if runtime.api_media_extensions.is_empty() {
        return Err(format!(
            "case {} profile {profile_name} api_media_extensions must not be empty",
            case.id
        ));
    }
    let accelerator = runtime.accelerator;
    if matches!(
        case.entry,
        EntryKind::Torrent
            | EntryKind::Subtitle
            | EntryKind::WordsMatcher
            | EntryKind::IsAnime
            | EntryKind::ContentVariant
            | EntryKind::Metavideo
    ) && accelerator != Accelerator::None
    {
        return Err(format!(
            "case {} profile {profile_name} entry {:?} does not use an accelerator",
            case.id, case.entry
        ));
    }
    if case.entry == EntryKind::Snapshot
        && case.options.isfile == Some(true)
        && accelerator != Accelerator::None
    {
        return Err(format!(
            "case {} profile {profile_name} MetaVideo snapshot does not use an accelerator",
            case.id
        ));
    }
    Ok(())
}

fn validate_input(case: &Case) -> Result<(), String> {
    let input = &case.input;
    if case.is_path {
        if input
            .path
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(format!(
                "case {} is_path=true must carry a non-empty input.path",
                case.id
            ));
        }
        if input.title.is_some() || input.subtitle.is_some() {
            return Err(format!(
                "case {} is_path=true must not carry input.title/subtitle",
                case.id
            ));
        }
    } else {
        if input
            .title
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(format!(
                "case {} is_path=false must carry a non-empty input.title",
                case.id
            ));
        }
        if input.path.is_some() {
            return Err(format!(
                "case {} is_path=false must not carry input.path",
                case.id
            ));
        }
        if input.original_title.is_some() {
            return Err(format!(
                "case {} input.original_title is only valid for path endpoints",
                case.id
            ));
        }
    }
    if input.original_title.is_some() {
        if case.entry != EntryKind::Endpoint || !case.is_path {
            return Err(format!(
                "case {} input.original_title is only valid for path endpoints",
                case.id
            ));
        }
        if input
            .original_title
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(format!(
                "case {} input.original_title must not be empty",
                case.id
            ));
        }
    }
    if case.entry == EntryKind::Endpoint && case.is_path && input.original_title.is_none() {
        return Err(format!(
            "case {} path endpoint must record input.original_title",
            case.id
        ));
    }
    if case.entry == EntryKind::Endpoint && input.custom_words.is_some() {
        return Err(format!(
            "case {} endpoint must pass custom words via options.custom_words",
            case.id
        ));
    }
    if let Some(words) = &input.custom_words {
        validate_nonempty_strings("input.custom_words", words)?;
    }
    Ok(())
}

fn validate_options(case: &Case) -> Result<(), String> {
    let options = &case.options;
    let entry = case.entry;

    if let Some(global_words) = &options.global_custom_words {
        if global_words.is_empty() {
            return Err(format!(
                "case {} global_custom_words must not be empty when present",
                case.id
            ));
        }
        validate_nonempty_strings("global_custom_words", global_words)?;
    }
    if let Some(mtype) = &options.mtype {
        if !matches!(mtype.as_str(), "未知" | "电视剧" | "电影" | "音乐") {
            return Err(format!("case {} has invalid mtype {mtype}", case.id));
        }
    }
    if let Some(rules) = &options.content_variant_rules {
        if rules.is_empty() {
            return Err(format!(
                "case {} content_variant_rules must not be empty when present",
                case.id
            ));
        }
        validate_nonempty_strings("content_variant_rules", rules)?;
    }
    if let Some(words) = &options.custom_words {
        if words.is_empty() {
            return Err(format!(
                "case {} options.custom_words must not be empty when present",
                case.id
            ));
        }
        validate_nonempty_strings("options.custom_words", words)?;
    }
    if let Some(web_source) = &options.web_source {
        if web_source.trim().is_empty() {
            return Err(format!(
                "case {} options.web_source must not be empty",
                case.id
            ));
        }
    }

    if options.global_custom_words.is_some()
        && !matches!(
            entry,
            EntryKind::Metainfo
                | EntryKind::Torrent
                | EntryKind::Subtitle
                | EntryKind::WordsMatcher
        )
    {
        return Err(format!(
            "case {} global_custom_words is not valid for entry {entry:?}",
            case.id
        ));
    }
    if options.mtype.is_some() && !matches!(entry, EntryKind::Metainfo | EntryKind::Torrent) {
        return Err(format!(
            "case {} mtype is not valid for entry {entry:?}",
            case.id
        ));
    }
    if options.isfile.is_some() && !matches!(entry, EntryKind::Metavideo | EntryKind::Snapshot) {
        return Err(format!(
            "case {} isfile is not valid for entry {entry:?}",
            case.id
        ));
    }
    if options.content_variant_rules.is_some() && entry != EntryKind::ContentVariant {
        return Err(format!(
            "case {} content_variant_rules is only valid for content_variant",
            case.id
        ));
    }
    if options.custom_words.is_some() && entry != EntryKind::Endpoint {
        return Err(format!(
            "case {} options.custom_words is only valid for endpoint",
            case.id
        ));
    }
    if options.web_source.is_some() && entry != EntryKind::Snapshot {
        return Err(format!(
            "case {} options.web_source is only valid for snapshot",
            case.id
        ));
    }

    let is_transfer_source = case
        .source
        .contains("tests/integration/transfer/test_transfer_execution_metadata.py::");
    if options.media_season.is_some()
        && (!is_transfer_source || entry != EntryKind::Metainfo || !case.is_path)
    {
        return Err(format!(
            "case {} options.media_season is only valid for transfer path cases",
            case.id
        ));
    }
    if is_transfer_source && options.media_season.is_none() {
        return Err(format!(
            "case {} transfer case must record options.media_season",
            case.id
        ));
    }
    if let Some(Some(season)) = options.media_season {
        if season < 0 {
            return Err(format!(
                "case {} options.media_season must be non-negative",
                case.id
            ));
        }
    }

    if entry == EntryKind::Torrent && options.mtype.as_deref() != Some("电视剧") {
        return Err(format!(
            "case {} torrent entry requires options.mtype = 电视剧",
            case.id
        ));
    }
    if entry == EntryKind::Subtitle && options.mtype.is_some() {
        return Err(format!(
            "case {} subtitle entry does not pass mtype",
            case.id
        ));
    }
    Ok(())
}

fn validate_entry(case: &Case) -> Result<(), String> {
    let entry = case.entry;
    if case.is_path && !matches!(entry, EntryKind::Metainfo | EntryKind::Endpoint) {
        return Err(format!(
            "case {} entry {entry:?} requires is_path=false",
            case.id
        ));
    }
    match entry {
        EntryKind::Torrent | EntryKind::Subtitle => {
            if case.input.subtitle.is_none() {
                return Err(format!(
                    "case {} {entry:?} entry requires input.subtitle",
                    case.id
                ));
            }
            if case.expected.season_episode.is_none() || case.expected.apply_words.is_none() {
                return Err(format!(
                    "case {} {entry:?} entry must assert season_episode and apply_words",
                    case.id
                ));
            }
        }
        EntryKind::Snapshot => {
            if case.input.subtitle.is_some() {
                return Err(format!(
                    "case {} snapshot entry does not accept input.subtitle",
                    case.id
                ));
            }
        }
        EntryKind::IsAnime => {
            if case.expected.is_anime.is_none() {
                return Err(format!(
                    "case {} is_anime entry must assert expected.is_anime",
                    case.id
                ));
            }
        }
        EntryKind::ContentVariant => {
            if case.expected.content_variant.is_none() {
                return Err(format!(
                    "case {} content_variant entry must assert expected.content_variant",
                    case.id
                ));
            }
        }
        EntryKind::WordsMatcher => {
            if case.expected.parsed_title.is_none() || case.expected.apply_words.is_none() {
                return Err(format!(
                    "case {} words_matcher entry must assert parsed_title and apply_words",
                    case.id
                ));
            }
        }
        EntryKind::Metainfo
        | EntryKind::Endpoint
        | EntryKind::FindMetainfo
        | EntryKind::Metavideo => {}
    }

    if !case.forbidden_fields.is_empty() {
        if !matches!(entry, EntryKind::Metainfo | EntryKind::FindMetainfo) {
            return Err(format!(
                "case {} forbidden_fields is only valid for metainfo/find_metainfo",
                case.id
            ));
        }
        validate_nonempty_strings("forbidden_fields", &case.forbidden_fields)?;
    }
    if !case.forbidden_title_substrings.is_empty() {
        if entry != EntryKind::FindMetainfo {
            return Err(format!(
                "case {} forbidden_title_substrings is only valid for find_metainfo",
                case.id
            ));
        }
        validate_nonempty_strings(
            "forbidden_title_substrings",
            &case.forbidden_title_substrings,
        )?;
    }
    Ok(())
}

fn input_contains_year(case: &Case, year: &str) -> bool {
    case.input
        .title
        .as_deref()
        .is_some_and(|text| text.contains(year))
        || case
            .input
            .path
            .as_deref()
            .is_some_and(|text| text.contains(year))
        || case
            .input
            .original_title
            .as_deref()
            .is_some_and(|text| text.contains(year))
}

fn validate_expected(case: &Case) -> Result<(), String> {
    let expected = &case.expected;
    if !expected.has_any_assertion() {
        return Err(format!(
            "case {} expected must assert at least one field",
            case.id
        ));
    }
    if let Some(Some(kind)) = &expected.kind {
        if kind.as_str() != "video" {
            return Err(format!(
                "case {} expected.kind must be video, got {kind}",
                case.id
            ));
        }
        if case.entry != EntryKind::Snapshot {
            return Err(format!(
                "case {} expected.kind is only valid for snapshot",
                case.id
            ));
        }
    }
    if let Some(Some(media_type)) = &expected.r#type {
        if !matches!(media_type.as_str(), "未知" | "电视剧" | "电影" | "音乐") {
            return Err(format!(
                "case {} has invalid expected.type {media_type}",
                case.id
            ));
        }
    }
    if expected.is_anime.is_some() && case.entry != EntryKind::IsAnime {
        return Err(format!(
            "case {} expected.is_anime is only valid for is_anime",
            case.id
        ));
    }
    if expected.parsed_title.is_some()
        && !matches!(
            case.entry,
            EntryKind::FindMetainfo | EntryKind::WordsMatcher
        )
    {
        return Err(format!(
            "case {} expected.parsed_title is only valid for find_metainfo/words_matcher",
            case.id
        ));
    }
    if expected.parsed_title_stripped.is_some() && case.entry != EntryKind::FindMetainfo {
        return Err(format!(
            "case {} expected.parsed_title_stripped is only valid for find_metainfo",
            case.id
        ));
    }
    if expected.content_variant_key.is_some() && expected.content_variant.is_none() {
        return Err(format!(
            "case {} expected.content_variant_key requires expected.content_variant",
            case.id
        ));
    }
    if let Some(Some(year)) = &expected.year {
        if !year.is_empty() && !input_contains_year(case, year) {
            return Err(format!(
                "case {} expected.year {year} does not occur in input.title/path/original_title",
                case.id
            ));
        }
    }
    if case.entry == EntryKind::Endpoint && case.is_path {
        let original = case.input.original_title.as_deref().ok_or_else(|| {
            format!(
                "case {} path endpoint must record input.original_title",
                case.id
            )
        })?;
        if !matches!(&expected.title, Some(Some(title)) if title == original) {
            return Err(format!(
                "case {} path endpoint expected.title must equal input.original_title",
                case.id
            ));
        }
    }
    if let Some(Some(web_source)) = &expected.web_source {
        if let Some(option_web_source) = &case.options.web_source {
            if option_web_source != web_source {
                return Err(format!(
                    "case {} expected.web_source must equal options.web_source",
                    case.id
                ));
            }
        }
    }
    if case.entry == EntryKind::Snapshot {
        if let Some(option_web_source) = &case.options.web_source {
            if !matches!(&expected.web_source, Some(Some(value)) if value == option_web_source) {
                return Err(format!(
                    "case {} snapshot must assert expected.web_source from options.web_source",
                    case.id
                ));
            }
        }
    }
    Ok(())
}

fn validate_case(case: &Case, profile_name: &str, runtime: &RuntimeConfig) -> Result<(), String> {
    parse_id(&case.id)?;
    validate_source(&case.source)?;
    validate_input(case)?;
    validate_options(case)?;
    validate_entry(case)?;
    validate_expected(case)?;
    validate_runtime(case, profile_name, runtime)?;
    Ok(())
}

fn validate_fixture(fixture: &FixtureFile) -> Result<(), String> {
    let mut ids = HashSet::new();
    let mut numbers: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut bodies: HashSet<CaseKey<'_>> = HashSet::new();
    let mut used_profiles: HashSet<&str> = HashSet::new();
    for case in &fixture.cases {
        let profile_name = case.options.runtime_profile.as_str();
        let runtime = fixture.runtime_profiles.get(profile_name).ok_or_else(|| {
            format!(
                "case {} references unknown runtime_profile {profile_name:?}",
                case.id
            )
        })?;
        used_profiles.insert(profile_name);
        validate_case(case, profile_name, runtime)?;
        if !ids.insert(case.id.clone()) {
            return Err(format!("duplicate case id {}", case.id));
        }
        let (prefix, number) = parse_id(&case.id)?;
        numbers.entry(prefix.to_string()).or_default().push(number);
        let key = CaseKey {
            entry: case.entry,
            input: &case.input,
            is_path: case.is_path,
            options: &case.options,
            runtime_config: runtime,
            expected: &case.expected,
            forbidden_fields: &case.forbidden_fields,
            forbidden_title_substrings: &case.forbidden_title_substrings,
        };
        if !bodies.insert(key) {
            return Err(format!(
                "duplicate case body (entry/input/is_path/options/runtime_config/expected/forbidden): {}",
                case.id
            ));
        }
    }
    let unused_profiles: Vec<&str> = fixture
        .runtime_profiles
        .keys()
        .filter(|name| !used_profiles.contains(name.as_str()))
        .map(String::as_str)
        .collect();
    if !unused_profiles.is_empty() {
        return Err(format!(
            "runtime_profiles contains unused profile(s): {}",
            unused_profiles.join(", ")
        ));
    }
    for (prefix, mut values) in numbers {
        values.sort_unstable();
        for (index, value) in values.iter().enumerate() {
            let expected = index as u32 + 1;
            if *value != expected {
                return Err(format!(
                    "prefix {prefix} must be numbered contiguously from 0001; got {values:?}"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn fixture_is_valid_typed_and_ids_are_unique() {
    let fixture = fixture_file();
    assert_eq!(
        fixture.cases.len(),
        407,
        "fixture must contain the full golden corpus (407 cases); update this lock intentionally when extending it"
    );
    assert_eq!(
        fixture.runtime_profiles.len(),
        5,
        "fixture must define exactly five runtime profiles"
    );
    let used_profiles: HashSet<&str> = fixture
        .cases
        .iter()
        .map(|case| case.options.runtime_profile.as_str())
        .collect();
    assert_eq!(
        used_profiles.len(),
        5,
        "all runtime profiles must be referenced"
    );
    assert!(
        fixture
            .runtime_profiles
            .keys()
            .all(|name| used_profiles.contains(name.as_str())),
        "every defined runtime profile must be referenced"
    );
    validate_fixture(&fixture).expect(
        "fixture must satisfy schema, provenance, runtime profile and uniqueness invariants",
    );
}

#[test]
fn runtime_profile_names_and_counts_are_locked() {
    let fixture = fixture_file();
    let expected = [
        ("default_rust", 169usize),
        ("default_none", 150),
        ("mkv_only", 85),
        ("mkv_ass", 2),
        ("default_fake", 1),
    ];
    assert_eq!(fixture.runtime_profiles.len(), expected.len());
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for case in &fixture.cases {
        *counts
            .entry(case.options.runtime_profile.as_str())
            .or_default() += 1;
    }
    let expected_counts: BTreeMap<&str, usize> = expected.iter().copied().collect();
    assert_eq!(counts, expected_counts);
    for (name, count) in expected {
        assert!(
            fixture.runtime_profiles.contains_key(name),
            "missing runtime profile {name}"
        );
        assert_eq!(
            counts.get(name),
            Some(&count),
            "unexpected reference count for runtime profile {name}"
        );
    }
}

#[test]
fn expected_null_is_distinct_from_absent() {
    let cases = fixture_cases();
    let with_null = cases
        .iter()
        .find(|case| case.id == "metavideo-0002")
        .expect("metavideo-0002 must exist");
    assert_eq!(with_null.expected.begin_season, Some(None));
    let absent = cases
        .iter()
        .find(|case| case.id == "titles-0001")
        .expect("titles-0001 must exist");
    assert_eq!(absent.expected.begin_season, None);
}

#[test]
fn media_season_preserves_null_zero_and_absent() {
    let cases = fixture_cases();
    let with_null = cases
        .iter()
        .find(|case| case.id == "transfer-0002")
        .expect("transfer-0002 must exist");
    assert_eq!(with_null.options.media_season, Some(None));
    let with_zero = cases
        .iter()
        .find(|case| case.id == "transfer-0004")
        .expect("transfer-0004 must exist");
    assert_eq!(with_zero.options.media_season, Some(Some(0)));
    let absent = cases
        .iter()
        .find(|case| case.id == "titles-0001")
        .expect("titles-0001 must exist");
    assert_eq!(absent.options.media_season, None);
}

fn fixture_value() -> Value {
    serde_json::from_str(FIXTURE).expect("fixture JSON must parse as a Value")
}

fn cases_array_mut(root: &mut Map<String, Value>) -> &mut Vec<Value> {
    root.get_mut("cases")
        .and_then(Value::as_array_mut)
        .expect("fixture must contain a cases array")
}

fn first_case_object_in_root(root: &mut Map<String, Value>) -> &mut Map<String, Value> {
    cases_array_mut(root)
        .first_mut()
        .and_then(Value::as_object_mut)
        .expect("fixture must contain at least one case object")
}

fn first_case_object(value: &mut Value) -> &mut Map<String, Value> {
    let root = value.as_object_mut().expect("fixture must be an object");
    first_case_object_in_root(root)
}

fn profile_object_mut<'a>(
    root: &'a mut Map<String, Value>,
    profile_name: &str,
) -> &'a mut Map<String, Value> {
    root.get_mut("runtime_profiles")
        .and_then(Value::as_object_mut)
        .and_then(|profiles| profiles.get_mut(profile_name))
        .and_then(Value::as_object_mut)
        .expect("profile must be an object")
}

fn object_field<'a>(case: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    case.get_mut(key)
        .and_then(Value::as_object_mut)
        .expect("case field must be an object")
}

fn assert_root_deserialize_fails(mut value: Value, mutate: impl FnOnce(&mut Map<String, Value>)) {
    let root = value.as_object_mut().expect("fixture must be an object");
    mutate(root);
    let text = serde_json::to_string(&value).expect("mutated fixture must serialize");
    assert!(
        serde_json::from_str::<FixtureFile>(&text).is_err(),
        "mutation must fail typed deserialization"
    );
}

fn assert_deserialize_fails(mut value: Value, mutate: impl FnOnce(&mut Map<String, Value>)) {
    let case = first_case_object(&mut value);
    mutate(case);
    let text = serde_json::to_string(&value).expect("mutated fixture must serialize");
    assert!(
        serde_json::from_str::<FixtureFile>(&text).is_err(),
        "mutation must fail typed deserialization"
    );
}

fn fixture_validation_error(
    mut value: Value,
    mutate: impl FnOnce(&mut Map<String, Value>),
) -> String {
    let root = value.as_object_mut().expect("fixture must be an object");
    mutate(root);
    let fixture: FixtureFile =
        serde_json::from_value(value).expect("mutation must remain typed-deserializable");
    validate_fixture(&fixture).expect_err("mutation must fail semantic validation")
}

fn assert_validation_fails(
    value: Value,
    mutate: impl FnOnce(&mut Map<String, Value>),
    expected_fragment: &str,
) {
    let error = fixture_validation_error(value, mutate);
    assert!(
        error.contains(expected_fragment),
        "unexpected validation error: {error}"
    );
}

#[test]
fn unknown_fields_are_rejected() {
    assert_root_deserialize_fails(fixture_value(), |root| {
        root.insert("unexpected".to_string(), Value::Bool(true));
    });
    assert_root_deserialize_fails(fixture_value(), |root| {
        let profile = profile_object_mut(root, "default_rust");
        profile.insert("unexpected".to_string(), Value::Bool(true));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        case.insert("unexpected".to_string(), Value::Bool(true));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        let input = object_field(case, "input");
        input.insert("unexpected".to_string(), Value::Bool(true));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        let options = object_field(case, "options");
        options.insert("unexpected".to_string(), Value::Bool(true));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        let expected = object_field(case, "expected");
        expected.insert("yaer".to_string(), Value::String("9999".to_string()));
    });
}

#[test]
fn invalid_entry_and_option_types_are_rejected() {
    assert_deserialize_fails(fixture_value(), |case| {
        case.insert("entry".to_string(), Value::String("bogus".to_string()));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        let options = object_field(case, "options");
        options.insert("mtype".to_string(), Value::Number(123.into()));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        case.insert(
            "forbidden_fields".to_string(),
            Value::String("tmdbid".to_string()),
        );
    });
}

#[test]
fn invalid_expected_input_and_runtime_types_are_rejected() {
    assert_deserialize_fails(fixture_value(), |case| {
        let expected = object_field(case, "expected");
        expected.insert("begin_season".to_string(), Value::String("1".to_string()));
    });
    assert_deserialize_fails(fixture_value(), |case| {
        let input = object_field(case, "input");
        input.insert("title".to_string(), Value::Number(123.into()));
    });
    assert_root_deserialize_fails(fixture_value(), |root| {
        let profile = profile_object_mut(root, "default_rust");
        profile.insert(
            "media_extensions".to_string(),
            Value::String(".mkv".to_string()),
        );
    });
    assert_root_deserialize_fails(fixture_value(), |root| {
        let profile = profile_object_mut(root, "default_rust");
        profile.insert(
            "accelerator".to_string(),
            Value::String("quantum".to_string()),
        );
    });
}

#[test]
fn missing_runtime_profile_is_rejected() {
    assert_deserialize_fails(fixture_value(), |case| {
        let options = object_field(case, "options");
        options.remove("runtime_profile");
    });
}

#[test]
fn unknown_runtime_profile_is_rejected() {
    let error = fixture_validation_error(fixture_value(), |root| {
        let case = first_case_object_in_root(root);
        let options = object_field(case, "options");
        options.insert(
            "runtime_profile".to_string(),
            Value::String("bogus_profile".to_string()),
        );
    });
    assert!(
        error.contains("titles-0001"),
        "error must name the case: {error}"
    );
    assert!(
        error.contains("bogus_profile"),
        "error must name the profile: {error}"
    );
}

#[test]
fn unused_runtime_profiles_are_rejected() {
    let mut fixture = fixture_file();
    let unused = fixture
        .runtime_profiles
        .get("default_rust")
        .cloned()
        .expect("default_rust must exist");
    fixture
        .runtime_profiles
        .insert("unused_profile".to_string(), unused);
    let error = validate_fixture(&fixture).expect_err("unused profiles must be rejected");
    assert!(
        error.contains("unused_profile"),
        "error must list the unused profile: {error}"
    );
}

#[test]
fn source_must_be_an_upstream_provenance_path() {
    assert_validation_fails(
        fixture_value(),
        |root| {
            let case = first_case_object_in_root(root);
            case.insert("source".to_string(), Value::String("x".to_string()));
        },
        "source",
    );
}

#[test]
fn expected_year_must_occur_in_the_input() {
    assert_validation_fails(
        fixture_value(),
        |root| {
            let case = first_case_object_in_root(root);
            let expected = object_field(case, "expected");
            expected.insert("year".to_string(), Value::String("9999".to_string()));
        },
        "expected.year",
    );
}

#[test]
fn duplicate_ids_and_non_contiguous_ids_are_rejected() {
    let mut fixture = fixture_file();
    let duplicate = fixture.cases[0].clone();
    fixture.cases.push(duplicate);
    let error = validate_fixture(&fixture).expect_err("duplicate ids must be rejected");
    assert!(
        error.contains("duplicate case id"),
        "unexpected error: {error}"
    );

    let mut fixture = fixture_file();
    fixture.cases[0].id = "titles-0099".to_string();
    let error = validate_fixture(&fixture).expect_err("non-contiguous ids must be rejected");
    assert!(
        error.contains("contiguously"),
        "unexpected validation error: {error}"
    );
}

#[test]
fn duplicate_case_body_is_rejected() {
    let mut fixture = fixture_file();
    let mut duplicate = fixture.cases[0].clone();
    duplicate.id = "duplicate-0001".to_string();
    fixture.cases.push(duplicate);
    let error = validate_fixture(&fixture).expect_err("duplicate case body must be rejected");
    assert!(
        error.contains("duplicate case body"),
        "unexpected validation error: {error}"
    );
}

fn fixture_with_mutated_input(id: &str, field: &str, value: &str) -> FixtureFile {
    let mut fixture = fixture_file();
    let case = fixture
        .cases
        .iter_mut()
        .find(|case| case.id == id)
        .expect("target case must exist");
    match field {
        "title" => case.input.title = Some(value.to_string()),
        "path" => case.input.path = Some(value.to_string()),
        "original_title" => case.input.original_title = Some(value.to_string()),
        _ => panic!("unsupported input field {field}"),
    }
    fixture
}

#[test]
fn whitespace_only_inputs_are_rejected() {
    let fixture = fixture_with_mutated_input("metainfo-0011", "title", "   ");
    let error = validate_fixture(&fixture).expect_err("whitespace title must be rejected");
    assert!(
        error.contains("non-empty input.title"),
        "unexpected validation error: {error}"
    );

    let fixture = fixture_with_mutated_input("metainfo-0001", "path", "   ");
    let error = validate_fixture(&fixture).expect_err("whitespace path must be rejected");
    assert!(
        error.contains("non-empty input.path"),
        "unexpected validation error: {error}"
    );

    let fixture = fixture_with_mutated_input("endpoint-0002", "original_title", "   ");
    let error = validate_fixture(&fixture).expect_err("whitespace original_title must be rejected");
    assert!(
        error.contains("input.original_title must not be empty"),
        "unexpected validation error: {error}"
    );
}
