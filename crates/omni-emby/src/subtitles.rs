//! 同目录外挂字幕发现：只扫描媒体所在目录一层，忽略符号链接与根目录外的路径。

use std::path::Path;

/// 单次字幕发现最多检查的目录条目数。
const MAX_SUBTITLE_ENTRIES: usize = 512;

/// 发现的外挂字幕。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSubtitle {
    /// 字幕绝对路径。
    pub path: String,
    /// 字幕格式（`ass` / `ssa` / `srt` / `vtt` / `sup`）。
    pub format: String,
    /// 语言标签。
    pub language: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 是否强制字幕。
    pub is_forced: bool,
    /// 是否默认字幕。
    pub is_default: bool,
}

/// 从扩展名解析字幕格式。
#[must_use]
pub fn subtitle_format_from_extension(extension: &str) -> Option<&'static str> {
    match extension.to_ascii_lowercase().as_str() {
        "ass" => Some("ass"),
        "ssa" => Some("ssa"),
        "srt" => Some("srt"),
        "vtt" => Some("vtt"),
        "sup" => Some("sup"),
        _ => None,
    }
}

/// 返回字幕格式对应的 Content-Type。
#[must_use]
pub fn subtitle_content_type(format: &str) -> &'static str {
    match format.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => "text/x-ssa",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "sup" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

/// 发现与媒体文件同目录、同文件名主干的外挂字幕。
///
/// 候选文件名必须为 `{media_stem}.<tokens>.<subtitle_ext>`（主干大小写敏感），
/// 其中间 token 用于识别语言与 `forced`/`default` 标记。目录条目数、符号链接、
/// 非普通文件与根目录 containment 都会被检查。
///
/// 与旧版不同，`read_dir` 失败（权限/IO 等）不再伪装成“没有字幕”：仅当目录或
/// 条目确实不存在（`NotFound`）时返回空列表，其它 I/O 错误原样返回，让增量扫描
/// 保留旧字幕并计入 `file_errors`，避免瞬时权限错误清空已有字幕。
pub fn discover_subtitles(
    media_path: &Path,
    root: &Path,
) -> Result<Vec<ExternalSubtitle>, std::io::Error> {
    let Some(parent) = media_path.parent() else {
        return Ok(Vec::new());
    };
    let Some(stem) = media_path.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(Vec::new());
    };
    if stem.is_empty() {
        return Ok(Vec::new());
    }
    // 媒体路径相对根目录的每一级组件都不得是 symlink/reparse point（即使指向根内）。
    // 符号链接/越界属于安全拒绝，按旧语义视为“无可发现字幕”；真实 I/O 错误上抛。
    match crate::stream::ensure_no_symlink_components(root, media_path) {
        Ok(()) => {}
        Err(crate::EmbyError::Io(error)) => return Err(error),
        Err(crate::EmbyError::NotFound)
        | Err(crate::EmbyError::Forbidden)
        | Err(crate::EmbyError::BadRequest) => return Ok(Vec::new()),
        Err(error) => {
            return Err(std::io::Error::other(format!(
                "subtitle containment check failed: {error}"
            )));
        }
    }
    let canonical_root = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let canonical_parent = match std::fs::canonicalize(parent) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if !canonical_parent.starts_with(&canonical_root) {
        return Ok(Vec::new());
    }
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let prefix = format!("{stem}.");
    let mut found = Vec::new();
    for entry in entries.take(MAX_SUBTITLE_ENTRIES) {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let (middle, extension) = match rest.rsplit_once('.') {
            Some((middle, extension)) => (middle, extension),
            None => ("", rest),
        };
        let Some(format) = subtitle_format_from_extension(extension) else {
            continue;
        };
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_symlink()
            || crate::stream::has_reparse_point(&metadata)
            || !metadata.is_file()
        {
            continue;
        }
        let (language, title, is_forced, is_default) = parse_middle_tokens(middle);
        found.push(ExternalSubtitle {
            path: parent.join(name).to_string_lossy().into_owned(),
            format: format.to_owned(),
            language,
            title,
            is_forced,
            is_default,
        });
    }
    found.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(found)
}

/// 解析中间 token：首个可识别 token 决定语言，`forced`/`default` 决定标记。
///
/// 标题保留原始中间 token（用 `.` 连接），为空时返回 `None`。
fn parse_middle_tokens(middle: &str) -> (Option<String>, Option<String>, bool, bool) {
    let mut language = None;
    let mut is_forced = false;
    let mut is_default = false;
    let mut tokens = Vec::new();
    if !middle.is_empty() {
        for token in middle.split('.') {
            tokens.push(token);
            let lower = token.to_ascii_lowercase();
            match lower.as_str() {
                "forced" | "force" => is_forced = true,
                "default" => is_default = true,
                "sdh" | "hi" => {}
                _ => {
                    if language.is_none() {
                        language = normalize_language(&lower);
                    }
                }
            }
        }
    }
    let title = if tokens.is_empty() {
        None
    } else {
        Some(tokens.join("."))
    };
    (language, title, is_forced, is_default)
}

/// 归一化语言 token（入参已小写）；仅接受显式映射或 2–3 位 ASCII 字母。
fn normalize_language(token: &str) -> Option<String> {
    match token {
        "zh" | "chs" | "chi" | "zho" | "zh-cn" | "zh-hans" => return Some("zh".to_owned()),
        "cht" | "zh-hant" | "zh-tw" => return Some("zh-Hant".to_owned()),
        "en" | "eng" => return Some("en".to_owned()),
        "ja" | "jpn" => return Some("ja".to_owned()),
        "ko" | "kor" => return Some("ko".to_owned()),
        _ => {}
    }
    if (2..=3).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        Some(token.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "omni-emby-subtitles-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir is created");
        dir
    }

    fn write_file(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"x").expect("fixture file is written");
    }

    fn file_name(subtitle: &ExternalSubtitle) -> String {
        Path::new(&subtitle.path)
            .file_name()
            .and_then(|name| name.to_str())
            .expect("subtitle file name is utf-8")
            .to_owned()
    }

    fn find<'a>(found: &'a [ExternalSubtitle], name: &str) -> &'a ExternalSubtitle {
        found
            .iter()
            .find(|subtitle| file_name(subtitle) == name)
            .expect("expected subtitle is discovered")
    }

    #[test]
    fn format_and_content_type_mapping() {
        assert_eq!(subtitle_format_from_extension("ASS"), Some("ass"));
        assert_eq!(subtitle_format_from_extension("ssa"), Some("ssa"));
        assert_eq!(subtitle_format_from_extension("srt"), Some("srt"));
        assert_eq!(subtitle_format_from_extension("Vtt"), Some("vtt"));
        assert_eq!(subtitle_format_from_extension("sup"), Some("sup"));
        assert_eq!(subtitle_format_from_extension("bak"), None);
        assert_eq!(subtitle_format_from_extension(""), None);

        assert_eq!(subtitle_content_type("ass"), "text/x-ssa");
        assert_eq!(subtitle_content_type("SSA"), "text/x-ssa");
        assert_eq!(subtitle_content_type("srt"), "application/x-subrip");
        assert_eq!(subtitle_content_type("vtt"), "text/vtt");
        assert_eq!(subtitle_content_type("sup"), "application/octet-stream");
        assert_eq!(subtitle_content_type("unknown"), "application/octet-stream");
    }

    #[test]
    fn discovers_languages_flags_formats_and_order() {
        let dir = temp_dir("discover");
        for name in [
            "Movie.mkv",
            "Movie.zh.ass",
            "Movie.en.forced.srt",
            "Movie.chs.srt",
            "Movie.zz.vtt",
            "Movie.sup",
            "Other.zh.ass",
            "Movie.ass.bak",
        ] {
            write_file(&dir, name);
        }
        std::fs::create_dir_all(dir.join("Movie.dir.ass")).expect("subtitle-named dir");
        let media = dir.join("Movie.mkv");
        let found = discover_subtitles(&media, &dir).expect("discover");

        let names: Vec<String> = found.iter().map(file_name).collect();
        assert_eq!(
            names,
            [
                "Movie.chs.srt",
                "Movie.en.forced.srt",
                "Movie.sup",
                "Movie.zh.ass",
                "Movie.zz.vtt",
            ]
        );
        assert_eq!(found.len(), 5);

        let chs = find(&found, "Movie.chs.srt");
        assert_eq!(chs.format, "srt");
        assert_eq!(chs.language.as_deref(), Some("zh"));
        assert_eq!(chs.title.as_deref(), Some("chs"));
        assert!(!chs.is_forced);
        assert!(!chs.is_default);
        assert_eq!(
            chs.path,
            dir.join("Movie.chs.srt").to_string_lossy().into_owned()
        );

        let forced = find(&found, "Movie.en.forced.srt");
        assert_eq!(forced.format, "srt");
        assert_eq!(forced.language.as_deref(), Some("en"));
        assert_eq!(forced.title.as_deref(), Some("en.forced"));
        assert!(forced.is_forced);
        assert!(!forced.is_default);

        let sup = find(&found, "Movie.sup");
        assert_eq!(sup.format, "sup");
        assert_eq!(sup.language, None);
        assert_eq!(sup.title, None);
        assert!(!sup.is_forced);
        assert!(!sup.is_default);

        let ass = find(&found, "Movie.zh.ass");
        assert_eq!(ass.format, "ass");
        assert_eq!(ass.language.as_deref(), Some("zh"));
        assert_eq!(ass.title.as_deref(), Some("zh"));

        let other = find(&found, "Movie.zz.vtt");
        assert_eq!(other.format, "vtt");
        assert_eq!(other.language.as_deref(), Some("zz"));
        assert_eq!(other.title.as_deref(), Some("zz"));

        // Deterministic order is stable across repeated calls.
        assert_eq!(
            discover_subtitles(&media, &dir).expect("discover"),
            found,
            "discovery order is deterministic"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn normalizes_language_tokens_and_flags() {
        let dir = temp_dir("normalize");
        write_file(&dir, "Show.mkv");
        for name in [
            "Show.zh-Hans.default.ass",
            "Show.zh-Hant.srt",
            "Show.zh-tw.srt",
            "Show.zh-cn.ass",
            "Show.chi.srt",
            "Show.jpn.ass",
            "Show.kor.srt",
            "Show.eng.sdh.srt",
            "Show.en.hi.srt",
            "Show.fr.ass",
            "Show.FRA.SRT",
            "Show.srt",
            "Show.2020.srt",
            "Show.forced.srt",
        ] {
            write_file(&dir, name);
        }
        let found = discover_subtitles(&dir.join("Show.mkv"), &dir).expect("discover");
        assert_eq!(found.len(), 14);

        let hans = find(&found, "Show.zh-Hans.default.ass");
        assert_eq!(hans.language.as_deref(), Some("zh"));
        assert_eq!(hans.title.as_deref(), Some("zh-Hans.default"));
        assert!(hans.is_default);
        assert!(!hans.is_forced);
        assert_eq!(hans.format, "ass");

        assert_eq!(
            find(&found, "Show.zh-Hant.srt").language.as_deref(),
            Some("zh-Hant")
        );
        assert_eq!(
            find(&found, "Show.zh-tw.srt").language.as_deref(),
            Some("zh-Hant")
        );
        assert_eq!(
            find(&found, "Show.zh-cn.ass").language.as_deref(),
            Some("zh")
        );
        assert_eq!(find(&found, "Show.chi.srt").language.as_deref(), Some("zh"));
        assert_eq!(find(&found, "Show.jpn.ass").language.as_deref(), Some("ja"));
        assert_eq!(find(&found, "Show.kor.srt").language.as_deref(), Some("ko"));

        let sdh = find(&found, "Show.eng.sdh.srt");
        assert_eq!(sdh.language.as_deref(), Some("en"));
        assert_eq!(sdh.title.as_deref(), Some("eng.sdh"));
        assert!(!sdh.is_forced);

        let hi = find(&found, "Show.en.hi.srt");
        assert_eq!(hi.language.as_deref(), Some("en"));
        assert_eq!(hi.title.as_deref(), Some("en.hi"));

        assert_eq!(find(&found, "Show.fr.ass").language.as_deref(), Some("fr"));

        let upper = find(&found, "Show.FRA.SRT");
        assert_eq!(upper.format, "srt");
        assert_eq!(upper.language.as_deref(), Some("fra"));
        assert_eq!(upper.title.as_deref(), Some("FRA"));

        let bare = find(&found, "Show.srt");
        assert_eq!(bare.format, "srt");
        assert_eq!(bare.language, None);
        assert_eq!(bare.title, None);

        let numeric = find(&found, "Show.2020.srt");
        assert_eq!(numeric.language, None);
        assert_eq!(numeric.title.as_deref(), Some("2020"));

        let forced = find(&found, "Show.forced.srt");
        assert!(forced.is_forced);
        assert_eq!(forced.language, None);
        assert_eq!(forced.title.as_deref(), Some("forced"));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn ignores_unrelated_prefixes_and_case_mismatched_stems() {
        let dir = temp_dir("prefix");
        write_file(&dir, "Movie.mkv");
        for name in [
            "movie.zh.ass",
            "Movies.zh.ass",
            "Other.zh.ass",
            "Movie.ass.bak",
            "Movie.zh.txt",
        ] {
            write_file(&dir, name);
        }
        let found = discover_subtitles(&dir.join("Movie.mkv"), &dir).expect("discover");
        assert!(found.is_empty());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn skips_parent_outside_root() {
        let base = temp_dir("containment");
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::create_dir_all(&outside).expect("create outside");
        write_file(&outside, "Movie.mkv");
        write_file(&outside, "Movie.zh.ass");
        let found = discover_subtitles(&outside.join("Movie.mkv"), &root).expect("discover");
        assert!(found.is_empty());

        write_file(&root, "Movie.mkv");
        write_file(&root, "Movie.zh.ass");
        let found = discover_subtitles(&root.join("Movie.mkv"), &root).expect("discover");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].language.as_deref(), Some("zh"));
        std::fs::remove_dir_all(&base).expect("cleanup");
    }

    #[test]
    fn missing_or_invalid_paths_never_panic() {
        let dir = temp_dir("missing");
        assert!(
            discover_subtitles(&dir.join("Nope.mkv"), &dir)
                .expect("missing")
                .is_empty()
        );
        assert!(
            discover_subtitles(Path::new(""), &dir)
                .expect("empty")
                .is_empty()
        );
        assert!(
            discover_subtitles(&dir.join("Nope.mkv"), &dir.join("does-not-exist"))
                .expect("missing root")
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinked_subtitles() {
        let dir = temp_dir("symlink");
        let outside = temp_dir("symlink-outside");
        write_file(&dir, "Movie.mkv");
        std::fs::write(outside.join("target.srt"), b"x").expect("write target");
        std::os::unix::fs::symlink(outside.join("target.srt"), dir.join("Movie.en.srt"))
            .expect("create symlink");
        let found = discover_subtitles(&dir.join("Movie.mkv"), &dir).expect("discover");
        assert!(found.is_empty());
        std::fs::remove_dir_all(&dir).expect("cleanup");
        std::fs::remove_dir_all(&outside).expect("cleanup outside");
    }

    #[cfg(unix)]
    #[test]
    fn skips_media_under_symlinked_directory_inside_root() {
        let dir = temp_dir("symlink-dir");
        let real = dir.join("real");
        std::fs::create_dir_all(&real).expect("real dir");
        write_file(&real, "Movie.mkv");
        write_file(&real, "Movie.zh.ass");
        std::os::unix::fs::symlink(&real, dir.join("alias")).expect("dir symlink");
        assert_eq!(
            discover_subtitles(&real.join("Movie.mkv"), &dir)
                .expect("discover")
                .len(),
            1
        );
        assert!(
            discover_subtitles(&dir.join("alias").join("Movie.mkv"), &dir)
                .expect("symlink skip")
                .is_empty(),
            "symlinked directory inside root must not be traversed"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
