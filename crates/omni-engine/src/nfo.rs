//! 纯 Rust NFO 生成与封面 URL 解析。
//!
//! NFO 使用 `quick-xml` 的 [`Writer`] 逐事件构造：所有文本节点由库统一完成 XML
//! 转义，绝不通过字符串拼接注入 XML。识别结果（`omni-meta`）是必需输入；刮削
//! 结果（[`MediaInfo`]）可选，未配置上游时优雅降级仅用本地识别信息。

use std::path::{Path, PathBuf};

use omni_clients::MediaInfo;
use omni_meta::MetaInfo;
use quick_xml::Writer;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use url::Url;

/// NFO 生成错误。
#[derive(Debug, thiserror::Error)]
pub enum NfoError {
    /// XML 写入失败。
    #[error("nfo xml error: {0}")]
    Io(#[from] std::io::Error),
}

/// 生成标准 Kodi / Emby / Jellyfin / Plex 兼容的 XML NFO。
///
/// 电影输出 `<movie>`；剧集输出 `<episodedetails>`（包含季/集号与可用的分集
/// 标题、简介、播出日期）。`media` 为 `None` 时仅使用本地识别结果。
pub fn build_nfo_xml(
    meta: &MetaInfo,
    media: Option<&MediaInfo>,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<Vec<u8>, NfoError> {
    let is_episode =
        meta.media_type == omni_core::MediaType::Tv || season.is_some() || episode.is_some();
    let mut writer = Writer::new(Vec::with_capacity(1_024));
    writer.write_event(Event::Decl(BytesDecl::new(
        "1.0",
        Some("UTF-8"),
        Some("yes"),
    )))?;
    if is_episode {
        write_episode(&mut writer, meta, media, season, episode)?;
    } else {
        write_movie(&mut writer, meta, media)?;
    }
    Ok(writer.into_inner())
}

fn local_title(meta: &MetaInfo) -> &str {
    for candidate in [
        meta.name.as_str(),
        meta.cn_name.as_str(),
        meta.en_name.as_str(),
        meta.title.as_str(),
    ] {
        if !candidate.trim().is_empty() {
            return candidate.trim();
        }
    }
    "Unknown"
}

fn series_title(meta: &MetaInfo, media: Option<&MediaInfo>) -> String {
    media
        .map(|info| info.title.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| local_title(meta).to_owned())
}

fn resolved_year(meta: &MetaInfo, media: Option<&MediaInfo>) -> Option<String> {
    media
        .and_then(|info| info.year.as_deref())
        .map(str::trim)
        .filter(|year| !year.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let year = meta.year.trim();
            if year.is_empty() {
                None
            } else {
                Some(year.to_owned())
            }
        })
}

fn write_text(writer: &mut Writer<Vec<u8>>, tag: &str, value: &str) -> Result<(), std::io::Error> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    writer.write_event(Event::Start(BytesStart::new(tag)))?;
    writer.write_event(Event::Text(BytesText::new(trimmed)))?;
    writer.write_event(Event::End(BytesEnd::new(tag)))?;
    Ok(())
}

fn write_text_raw(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    value: &str,
) -> Result<(), std::io::Error> {
    writer.write_event(Event::Start(BytesStart::new(tag)))?;
    writer.write_event(Event::Text(BytesText::new(value)))?;
    writer.write_event(Event::End(BytesEnd::new(tag)))?;
    Ok(())
}

fn write_number(
    writer: &mut Writer<Vec<u8>>,
    tag: &str,
    value: Option<i64>,
) -> Result<(), std::io::Error> {
    if let Some(value) = value {
        write_text_raw(writer, tag, &value.to_string())?;
    }
    Ok(())
}

fn write_uniqueid(
    writer: &mut Writer<Vec<u8>>,
    id_type: &str,
    value: &str,
    default: bool,
) -> Result<(), std::io::Error> {
    let mut start = BytesStart::new("uniqueid");
    start.push_attribute(("type", id_type));
    start.push_attribute(("default", if default { "true" } else { "false" }));
    writer.write_event(Event::Start(start))?;
    writer.write_event(Event::Text(BytesText::new(value)))?;
    writer.write_event(Event::End(BytesEnd::new("uniqueid")))?;
    Ok(())
}

fn resolved_tmdb_id(meta: &MetaInfo, media: Option<&MediaInfo>) -> Option<String> {
    if let Some(info) = media {
        if let Some(id) = info.tmdb_id {
            return Some(id.to_string());
        }
    }
    if meta
        .media_source
        .as_deref()
        .is_some_and(|source| source.eq_ignore_ascii_case("tmdb"))
    {
        if let Some(id) = meta
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    None
}

fn resolved_douban_id(meta: &MetaInfo, media: Option<&MediaInfo>) -> Option<String> {
    if let Some(info) = media {
        if let Some(id) = info
            .douban_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    if meta
        .media_source
        .as_deref()
        .is_some_and(|source| source.eq_ignore_ascii_case("douban"))
    {
        if let Some(id) = meta
            .media_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    None
}

fn resolved_imdb_id(media: Option<&MediaInfo>) -> Option<String> {
    media
        .and_then(|info| info.imdb_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn write_common_ids(
    writer: &mut Writer<Vec<u8>>,
    meta: &MetaInfo,
    media: Option<&MediaInfo>,
) -> Result<(), std::io::Error> {
    let tmdb = resolved_tmdb_id(meta, media);
    let douban = resolved_douban_id(meta, media);
    let imdb = resolved_imdb_id(media);
    if let Some(id) = &tmdb {
        write_text(writer, "tmdbid", id)?;
    }
    if let Some(id) = &douban {
        write_text(writer, "doubanid", id)?;
    }
    if let Some(id) = &imdb {
        write_text(writer, "imdbid", id)?;
    }
    if let Some(id) = &tmdb {
        write_uniqueid(writer, "tmdb", id, true)?;
    }
    if let Some(id) = &imdb {
        write_uniqueid(writer, "imdb", id, tmdb.is_none())?;
    }
    if let Some(id) = &douban {
        write_uniqueid(writer, "douban", id, tmdb.is_none() && imdb.is_none())?;
    }
    Ok(())
}

fn write_genres(
    writer: &mut Writer<Vec<u8>>,
    media: Option<&MediaInfo>,
) -> Result<(), std::io::Error> {
    let Some(info) = media else {
        return Ok(());
    };
    for genre in &info.genres {
        write_text(writer, "genre", genre)?;
    }
    Ok(())
}

fn write_artwork(
    writer: &mut Writer<Vec<u8>>,
    media: Option<&MediaInfo>,
) -> Result<(), std::io::Error> {
    let Some(info) = media else {
        return Ok(());
    };
    if let Some(poster) = info
        .poster_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let mut start = BytesStart::new("thumb");
        start.push_attribute(("aspect", "poster"));
        writer.write_event(Event::Start(start))?;
        writer.write_event(Event::Text(BytesText::new(poster)))?;
        writer.write_event(Event::End(BytesEnd::new("thumb")))?;
    }
    if let Some(backdrop) = info
        .backdrop_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        writer.write_event(Event::Start(BytesStart::new("fanart")))?;
        writer.write_event(Event::Start(BytesStart::new("thumb")))?;
        writer.write_event(Event::Text(BytesText::new(backdrop)))?;
        writer.write_event(Event::End(BytesEnd::new("thumb")))?;
        writer.write_event(Event::End(BytesEnd::new("fanart")))?;
    }
    Ok(())
}

fn write_movie(
    writer: &mut Writer<Vec<u8>>,
    meta: &MetaInfo,
    media: Option<&MediaInfo>,
) -> Result<(), NfoError> {
    writer.write_event(Event::Start(BytesStart::new("movie")))?;
    let title = series_title(meta, media);
    write_text(writer, "title", &title)?;
    if let Some(info) = media {
        if let Some(original) = info.original_title.as_deref() {
            write_text(writer, "originaltitle", original)?;
        }
        write_text(writer, "plot", info.overview.as_deref().unwrap_or(""))?;
        write_text(writer, "tagline", info.tagline.as_deref().unwrap_or(""))?;
        if let Some(runtime) = info.runtime {
            write_number(writer, "runtime", Some(i64::from(runtime)))?;
        }
        if let Some(rating) = info.vote_average {
            write_text_raw(writer, "rating", &format!("{rating:.1}"))?;
        }
        write_text(writer, "status", info.status.as_deref().unwrap_or(""))?;
        write_text(writer, "source", &info.source)?;
    }
    if let Some(year) = resolved_year(meta, media) {
        write_text(writer, "year", &year)?;
    }
    write_common_ids(writer, meta, media)?;
    write_genres(writer, media)?;
    write_artwork(writer, media)?;
    writer.write_event(Event::End(BytesEnd::new("movie")))?;
    Ok(())
}

fn episode_info(
    media: Option<&MediaInfo>,
    season: Option<i64>,
    episode: Option<i64>,
) -> Option<&omni_clients::EpisodeInfo> {
    let info = media?;
    let season = u32::try_from(season?).ok()?;
    let episode = u32::try_from(episode?).ok()?;
    info.seasons
        .iter()
        .find(|entry| entry.season_number == season)
        .and_then(|entry| {
            entry
                .episodes
                .iter()
                .find(|item| item.episode_number == Some(episode))
        })
}

fn write_episode(
    writer: &mut Writer<Vec<u8>>,
    meta: &MetaInfo,
    media: Option<&MediaInfo>,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<(), NfoError> {
    let detail = episode_info(media, season, episode);
    writer.write_event(Event::Start(BytesStart::new("episodedetails")))?;
    let show = series_title(meta, media);
    let title = detail
        .map(|item| item.name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match (season, episode) {
            (Some(season), Some(episode)) => format!("{show} S{season:02}E{episode:02}"),
            _ => show.clone(),
        });
    write_text(writer, "title", &title)?;
    write_text(writer, "showtitle", &show)?;
    write_number(writer, "season", season.or(meta.begin_season))?;
    write_number(writer, "episode", episode.or(meta.begin_episode))?;
    if let Some(year) = resolved_year(meta, media) {
        write_text(writer, "year", &year)?;
    }
    let plot = detail
        .and_then(|item| item.overview.as_deref())
        .or_else(|| media.and_then(|info| info.overview.as_deref()));
    write_text(writer, "plot", plot.unwrap_or(""))?;
    if let Some(aired) = detail.and_then(|item| item.air_date.as_deref()) {
        write_text(writer, "aired", aired)?;
    }
    if let Some(runtime) = detail
        .and_then(|item| item.runtime)
        .or_else(|| media.and_then(|info| info.runtime))
    {
        write_number(writer, "runtime", Some(i64::from(runtime)))?;
    }
    let rating = detail
        .and_then(|item| item.vote_average)
        .or_else(|| media.and_then(|info| info.vote_average));
    if let Some(rating) = rating {
        write_text_raw(writer, "rating", &format!("{rating:.1}"))?;
    }
    if let Some(info) = media {
        write_text(writer, "source", &info.source)?;
    }
    write_common_ids(writer, meta, media)?;
    write_genres(writer, media)?;
    write_artwork(writer, media)?;
    writer.write_event(Event::End(BytesEnd::new("episodedetails")))?;
    Ok(())
}

/// 与目标视频同目录同名的 `.nfo` 路径。
#[must_use]
pub fn nfo_path_for(target: &Path) -> PathBuf {
    target.with_extension("nfo")
}

/// 封面与背景图的目标文件名（与视频同目录）。
#[must_use]
pub fn artwork_paths(directory: &Path) -> (PathBuf, PathBuf) {
    (directory.join("poster.jpg"), directory.join("fanart.jpg"))
}

/// 将 `poster_path` / `backdrop_path` 解析为可下载的绝对 URL。
///
/// 仅接受绝对 `http`/`https` URL 或 TMDB 以 `/` 开头的相对路径；拒绝 `file:`、
/// 带 userinfo/query/fragment 或控制字符的输入。
#[must_use]
pub fn artwork_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let candidate = if trimmed.starts_with('/') {
        format!("https://image.tmdb.org/t/p/w780{trimmed}")
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        return None;
    };
    omni_clients::validate_base_url(&candidate).ok()?;
    Url::parse(&candidate).ok()
}

#[cfg(test)]
mod tests {
    use omni_clients::{EpisodeInfo, MediaInfo, SeasonInfo};
    use omni_core::MediaType;
    use omni_meta::MetaInfo;
    use quick_xml::Reader;
    use quick_xml::events::Event;

    use super::{artwork_paths, artwork_url, build_nfo_xml, nfo_path_for};

    fn meta(media_type: MediaType, title: &str) -> MetaInfo {
        MetaInfo {
            media_type,
            name: title.to_owned(),
            title: title.to_owned(),
            cn_name: title.to_owned(),
            en_name: title.to_owned(),
            ..MetaInfo::default()
        }
    }

    fn parse_texts(xml: &str) -> Vec<(String, String)> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(false);
        let mut stack: Vec<String> = Vec::new();
        let mut out = Vec::new();
        loop {
            match reader.read_event().expect("xml parses") {
                Event::Start(start) => {
                    stack.push(String::from_utf8_lossy(start.name().as_ref()).into_owned());
                }
                Event::Text(text) => {
                    let value = text.unescape().expect("text unescapes").into_owned();
                    if let Some(tag) = stack.last() {
                        out.push((tag.clone(), value));
                    }
                }
                Event::End(_) => {
                    stack.pop();
                }
                Event::Eof => break,
                _ => {}
            }
        }
        out
    }

    #[test]
    fn movie_nfo_escapes_xml_metacharacters_and_round_trips() {
        let mut meta = meta(MediaType::Movie, "A & B <C> \"D\" ]]> 'E'");
        meta.year = "2024".to_owned();
        meta.media_source = Some("tmdb".to_owned());
        meta.media_id = Some("123".to_owned());
        let media = MediaInfo {
            media_type: MediaType::Movie,
            title: "A & B <C> \"D\" ]]> 'E'".to_owned(),
            original_title: Some("Orig & <Title>".to_owned()),
            year: Some("2024".to_owned()),
            tmdb_id: Some(123),
            overview: Some("Plot with <script>alert('x')</script> & entities".to_owned()),
            poster_path: Some("/poster.jpg".to_owned()),
            backdrop_path: Some("https://img.example/backdrop.jpg".to_owned()),
            vote_average: Some(8.25),
            runtime: Some(120),
            genres: vec!["Action & Adventure".to_owned(), "Sci-Fi <2024>".to_owned()],
            source: "tmdb".to_owned(),
            ..MediaInfo::default()
        };
        let bytes = build_nfo_xml(&meta, Some(&media), None, None).expect("nfo builds");
        let xml = String::from_utf8(bytes).expect("utf8");
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>"));
        assert!(xml.contains("<movie>"));
        assert!(
            xml.contains("<title>A &amp; B &lt;C&gt; &quot;D&quot; ]]&gt; &apos;E&apos;</title>")
        );
        assert!(!xml.contains("<script>"));
        let texts = parse_texts(&xml);
        let title = texts
            .iter()
            .find(|(tag, _)| tag == "title")
            .map(|(_, value)| value.as_str());
        assert_eq!(title, Some("A & B <C> \"D\" ]]> 'E'"));
        let plot = texts
            .iter()
            .find(|(tag, _)| tag == "plot")
            .map(|(_, value)| value.as_str());
        assert_eq!(
            plot,
            Some("Plot with <script>alert('x')</script> & entities")
        );
        assert!(
            texts
                .iter()
                .any(|(tag, value)| tag == "tmdbid" && value == "123")
        );
        assert!(
            texts
                .iter()
                .any(|(tag, value)| tag == "originaltitle" && value == "Orig & <Title>")
        );
        assert!(
            texts
                .iter()
                .any(|(tag, value)| tag == "rating" && value == "8.2")
        );
        assert!(
            texts
                .iter()
                .any(|(tag, value)| tag == "genre" && value == "Action & Adventure")
        );
        assert!(xml.contains("<uniqueid type=\"tmdb\" default=\"true\">123</uniqueid>"));
    }

    #[test]
    fn episode_nfo_uses_episode_details_and_local_fallback() {
        let mut meta = meta(MediaType::Tv, "Show & Tell");
        meta.begin_season = Some(2);
        meta.begin_episode = Some(3);
        meta.media_source = Some("douban".to_owned());
        meta.media_id = Some("999".to_owned());
        let media = MediaInfo {
            media_type: MediaType::Tv,
            title: "Show & Tell".to_owned(),
            year: Some("2021".to_owned()),
            douban_id: Some("999".to_owned()),
            overview: Some("Series plot".to_owned()),
            seasons: vec![SeasonInfo {
                season_number: 2,
                episodes: vec![EpisodeInfo {
                    episode_number: Some(3),
                    name: "Ep <Three> & More".to_owned(),
                    overview: Some("Episode plot <b>bold</b>".to_owned()),
                    air_date: Some("2021-05-01".to_owned()),
                    runtime: Some(42),
                    vote_average: Some(7.5),
                    ..EpisodeInfo::default()
                }],
                ..SeasonInfo::default()
            }],
            source: "douban".to_owned(),
            ..MediaInfo::default()
        };
        let xml = String::from_utf8(
            build_nfo_xml(&meta, Some(&media), Some(2), Some(3)).expect("nfo builds"),
        )
        .expect("utf8");
        assert!(xml.contains("<episodedetails>"));
        assert!(xml.contains("<title>Ep &lt;Three&gt; &amp; More</title>"));
        assert!(xml.contains("<showtitle>Show &amp; Tell</showtitle>"));
        assert!(xml.contains("<season>2</season>"));
        assert!(xml.contains("<episode>3</episode>"));
        assert!(xml.contains("<aired>2021-05-01</aired>"));
        assert!(xml.contains("<doubanid>999</doubanid>"));
        assert!(xml.contains("<uniqueid type=\"douban\" default=\"true\">999</uniqueid>"));

        // 无刮削结果：仅用本地识别结果生成合法 NFO。
        let fallback =
            String::from_utf8(build_nfo_xml(&meta, None, Some(2), Some(3)).expect("fallback nfo"))
                .expect("utf8");
        assert!(fallback.contains("<episodedetails>"));
        assert!(fallback.contains("<showtitle>Show &amp; Tell</showtitle>"));
        assert!(fallback.contains("<season>2</season>"));
        assert!(fallback.contains("<episode>3</episode>"));
        assert!(fallback.contains("<doubanid>999</doubanid>"));
    }

    #[test]
    fn nfo_and_artwork_paths_are_derived_safely() {
        let target = std::path::Path::new("/library/Movie (2024).mkv");
        assert_eq!(
            nfo_path_for(target),
            std::path::PathBuf::from("/library/Movie (2024).nfo")
        );
        let (poster, fanart) = artwork_paths(std::path::Path::new("/library"));
        assert_eq_path(&poster, "/library/poster.jpg");
        assert_eq!(fanart, std::path::PathBuf::from("/library/fanart.jpg"));
        assert_eq!(
            artwork_url("/abc.jpg").map(|url| url.to_string()),
            Some("https://image.tmdb.org/t/p/w780/abc.jpg".to_owned())
        );
        assert_eq!(
            artwork_url("https://img.example/p.jpg").map(|url| url.to_string()),
            Some("https://img.example/p.jpg".to_owned())
        );
        for bad in [
            "",
            "file:///etc/passwd",
            "https://user:pw@img.example/p.jpg",
            "https://img.example/p.jpg?x=1",
            "https://img.example/p.jpg#frag",
            "../secret.jpg",
            "http://img.example/\u{0000}",
        ] {
            assert!(artwork_url(bad).is_none(), "should reject {bad:?}");
        }
    }

    fn assert_eq_path(actual: &std::path::Path, expected: &str) {
        assert_eq!(actual, std::path::Path::new(expected));
    }
}
