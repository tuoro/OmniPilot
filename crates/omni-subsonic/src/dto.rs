//! 音乐目录视图与 Subsonic DTO 构造（艺术家/专辑/歌曲/索引）。
//!
//! 仅暴露启用的 `LibraryRootKind::Music` 根目录中的 `MusicAlbum` 与 `Audio` 条目；
//! 有声书根目录与条目在视图层即被过滤，绝不进入任何 DTO。歌曲 `path` 一律为
//! 相对根目录的路径（正斜杠），绝不输出宿主绝对路径。

use std::cmp::Ordering;
use std::path::{Component, Path};

use omni_emby::media_content_type;
use omni_storage::{LibraryItem, LibraryItemType, LibraryRoot, LibraryRootKind};

use crate::SubsonicState;
use crate::error::ApiError;
use crate::response::Node;
use crate::util::{iso8601_utc, non_empty, sha256_hex};

/// 100ns ticks 每秒。
const TICKS_PER_SECOND: i64 = 10_000_000;

/// 专辑展示艺术家：`album_artist` → `artist` → `"Unknown Artist"`（空白视为缺失）。
pub(crate) fn artist_name(album: &LibraryItem) -> String {
    non_empty(&album.album_artist)
        .or_else(|| non_empty(&album.artist))
        .unwrap_or("Unknown Artist")
        .to_owned()
}

/// 合成艺术家 ID：`ar-` + SHA-256(艺术家名) 的前 16 位十六进制。
pub(crate) fn artist_id(name: &str) -> String {
    let digest = sha256_hex(name.as_bytes());
    let prefix: String = digest.chars().take(16).collect();
    format!("ar-{prefix}")
}

/// 艺术家摘要节点：`{id, name, albumCount}`。
pub(crate) fn artist_summary_node(name: &str, album_count: i64) -> Node {
    Node::new("artist")
        .attr("id", artist_id(name))
        .attr("name", name.to_owned())
        .attr("albumCount", album_count)
}

/// 索引首字符：ASCII 字母大写；其余（含非 ASCII 与数字）归入 `#`。
pub(crate) fn index_letter(name: &str) -> String {
    match name.chars().next() {
        Some(character) if character.is_ascii_alphabetic() => {
            character.to_ascii_uppercase().to_string()
        }
        _ => "#".to_owned(),
    }
}

/// 索引排序：A–Z 升序，`#` 最后。
pub(crate) fn index_compare(left: &str, right: &str) -> Ordering {
    match (left == "#", right == "#") {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => left.cmp(right),
    }
}

/// 歌曲排序：`(season_number, episode_number, title, id)` 升序，缺失序号按 0。
pub(crate) fn compare_songs(left: &LibraryItem, right: &LibraryItem) -> Ordering {
    left.season_number
        .unwrap_or(0)
        .cmp(&right.season_number.unwrap_or(0))
        .then_with(|| {
            left.episode_number
                .unwrap_or(0)
                .cmp(&right.episode_number.unwrap_or(0))
        })
        .then_with(|| left.title.to_lowercase().cmp(&right.title.to_lowercase()))
        .then_with(|| left.title.cmp(&right.title))
        .then_with(|| left.id.cmp(&right.id))
}

/// 时长换算：100ns ticks → 秒（负数与缺失按 0）。
pub(crate) fn duration_seconds(ticks: Option<i64>) -> i64 {
    ticks.unwrap_or(0).max(0) / TICKS_PER_SECOND
}

/// 音频扩展名（小写、无点）：优先 `container`，否则取路径扩展名。
pub(crate) fn audio_suffix(container: &Option<String>, path: &str) -> String {
    let from_container = container
        .as_deref()
        .map(str::trim)
        .map(|value| value.trim_start_matches('.'))
        .filter(|value| !value.is_empty());
    let raw = from_container.or_else(|| {
        Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
    });
    raw.unwrap_or_default().to_ascii_lowercase()
}

/// 把条目绝对路径转换为相对启用根目录的正斜杠路径；越界/绝对路径外泄时返回 `None`。
pub(crate) fn relative_media_path(root_path: &str, item_path: &str) -> Option<String> {
    let item = Path::new(item_path);
    let relative = match item.strip_prefix(Path::new(root_path)) {
        Ok(relative) => relative,
        Err(_) => {
            if item.is_absolute() {
                return None;
            }
            item
        }
    };
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// 专辑摘要节点（不含 `song` 列表）。
///
/// 字段：`id, name, artist, artistId, coverArt, songCount, duration, created`，
/// 可选 `year, genre, starred`。`song_count` 与 `duration` 由 SQL 聚合得到，
/// 语义与逐曲 `duration_seconds` 求和一致。
pub(crate) fn album_summary(
    album: &LibraryItem,
    song_count: i64,
    duration: i64,
    starred: bool,
) -> Node {
    let artist = artist_name(album);
    let mut node = Node::new("album")
        .attr("id", format!("al-{}", album.id))
        .attr("name", album.title.clone())
        .attr("artist", artist.clone())
        .attr("artistId", artist_id(&artist))
        .attr("coverArt", format!("al-{}", album.id))
        .attr("songCount", song_count)
        .attr("duration", duration)
        .attr("created", iso8601_utc(album.created_at));
    if let Some(year) = album.year {
        node = node.attr("year", year);
    }
    if let Some(genre) = non_empty(&album.genre) {
        node = node.attr("genre", genre.to_owned());
    }
    if starred {
        node = node.attr("starred", iso8601_utc(album.updated_at));
    }
    node
}

/// 歌曲节点（`getSong` / `getAlbum` / `search3` / `getStarred2` 共用）。
///
/// 字段：`id, parent, isDir, title, album, artist, albumArtist, track, discNumber,
/// year, genre, coverArt, size, contentType, suffix, duration, bitRate, path, starred`；
/// 可选字段仅在值存在时输出。`path` 只输出相对根目录的正斜杠路径。
pub(crate) fn song_node(
    song: &LibraryItem,
    album: Option<&LibraryItem>,
    root: &LibraryRoot,
    starred: bool,
) -> Node {
    let suffix = audio_suffix(&song.container, &song.path);
    let content_type = media_content_type(&suffix);
    let album_artist = album.map(artist_name);
    let artist = non_empty(&song.artist)
        .map(str::to_owned)
        .or_else(|| album_artist.clone())
        .unwrap_or_else(|| "Unknown Artist".to_owned());
    let album_artist_name = non_empty(&song.album_artist)
        .map(str::to_owned)
        .or(album_artist)
        .unwrap_or_else(|| artist.clone());

    let mut node = Node::new("song").attr("id", format!("tr-{}", song.id));
    if let Some(parent_id) = song.parent_id {
        node = node.attr("parent", format!("al-{parent_id}"));
    }
    node = node
        .attr("isDir", false)
        .attr("title", song.title.clone())
        .attr(
            "album",
            album.map(|item| item.title.clone()).unwrap_or_default(),
        )
        .attr("artist", artist)
        .attr("albumArtist", album_artist_name);
    if let Some(track) = song.episode_number {
        node = node.attr("track", track);
    }
    if let Some(disc) = song.season_number {
        node = node.attr("discNumber", disc);
    }
    if let Some(year) = song.year.or_else(|| album.and_then(|item| item.year)) {
        node = node.attr("year", year);
    }
    let genre = non_empty(&song.genre)
        .map(str::to_owned)
        .or_else(|| album.and_then(|item| non_empty(&item.genre).map(str::to_owned)));
    if let Some(genre) = genre {
        node = node.attr("genre", genre);
    }
    let cover = album
        .map(|item| format!("al-{}", item.id))
        .unwrap_or_else(|| format!("tr-{}", song.id));
    node = node
        .attr("coverArt", cover)
        .attr("size", song.file_size.unwrap_or(0).max(0))
        .attr("contentType", content_type)
        .attr("suffix", suffix)
        .attr("duration", duration_seconds(song.duration_ticks));
    if let Some(bitrate) = song.bitrate_kbps {
        node = node.attr("bitRate", bitrate);
    }
    if let Some(path) = relative_media_path(&root.path, &song.path) {
        node = node.attr("path", path);
    }
    if starred {
        node = node.attr("starred", iso8601_utc(song.updated_at));
    }
    node
}

/// 解析 `<prefix><positive i64>` 形式的条目 ID；非法/溢出/非正数返回 `None`。
fn parse_prefixed_id(raw: &str, prefix: &str) -> Option<i64> {
    let digits = raw.strip_prefix(prefix)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i64>().ok().filter(|id| *id > 0)
}

/// 解析 `tr-<id>`：必须是启用 Music 根目录内的 `Audio` 条目（拒绝有声书根/条目与 .strm）。
pub(crate) async fn resolve_track(
    state: &SubsonicState,
    raw_id: &str,
) -> Result<(LibraryItem, LibraryRoot), ApiError> {
    let item_id = parse_prefixed_id(raw_id, "tr-").ok_or_else(ApiError::not_found)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(ApiError::not_found)?;
    if item.item_type != LibraryItemType::Audio || item.is_strm {
        return Err(ApiError::not_found());
    }
    let root = state
        .library
        .get_root(item.root_id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(ApiError::not_found)?;
    if !root.enabled || root.kind != LibraryRootKind::Music {
        return Err(ApiError::not_found());
    }
    Ok((item, root))
}

/// 解析 `al-<id>`：必须是启用 Music 根目录内的 `MusicAlbum` 条目。
pub(crate) async fn resolve_album(
    state: &SubsonicState,
    raw_id: &str,
) -> Result<(LibraryItem, LibraryRoot), ApiError> {
    let item_id = parse_prefixed_id(raw_id, "al-").ok_or_else(ApiError::not_found)?;
    let item = state
        .library
        .get_visible_item(item_id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(ApiError::not_found)?;
    if item.item_type != LibraryItemType::MusicAlbum {
        return Err(ApiError::not_found());
    }
    let root = state
        .library
        .get_root(item.root_id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(ApiError::not_found)?;
    if !root.enabled || root.kind != LibraryRootKind::Music {
        return Err(ApiError::not_found());
    }
    Ok((item, root))
}

#[cfg(test)]
mod tests {
    use super::{
        artist_id, audio_suffix, duration_seconds, index_compare, index_letter, parse_prefixed_id,
        relative_media_path,
    };

    #[test]
    fn artist_id_is_deterministic_ar_prefix_with_16_hex() {
        let id = artist_id("Artist");
        assert!(id.starts_with("ar-"));
        assert_eq!(id.len(), 19);
        assert!(
            id["ar-".len()..]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        );
        assert_eq!(id, artist_id("Artist"));
        assert_ne!(id, artist_id("Artist 2"));
        assert_ne!(artist_id("Unknown Artist"), id);
    }

    #[test]
    fn index_letter_maps_ascii_to_upper_and_other_to_hash() {
        assert_eq!(index_letter("beatles"), "B");
        assert_eq!(index_letter("Adele"), "A");
        assert_eq!(index_letter("未知"), "#");
        assert_eq!(index_letter("123"), "#");
        assert_eq!(index_letter(""), "#");
    }

    #[test]
    fn index_order_puts_hash_last() {
        let mut names = vec!["#", "B", "A", "C"];
        names.sort_by(|left, right| index_compare(left, right));
        assert_eq!(names, vec!["A", "B", "C", "#"]);
    }

    #[test]
    fn relative_path_strips_root_and_uses_forward_slashes() {
        assert_eq!(
            relative_media_path("/srv/music", "/srv/music/Artist/Album/01.mp3").as_deref(),
            Some("Artist/Album/01.mp3")
        );
        assert_eq!(
            relative_media_path("/srv/music", "/srv/music-other/01.mp3"),
            None
        );
        assert_eq!(relative_media_path("/srv/music", "/etc/passwd"), None);
        assert_eq!(relative_media_path("/srv/music", "/srv/music"), None);
        assert_eq!(
            relative_media_path("/srv/music", "/srv/music/Artist/../secret.mp3"),
            None
        );
        assert_eq!(
            relative_media_path("/srv/music", "Artist/Album/01.mp3").as_deref(),
            Some("Artist/Album/01.mp3")
        );
    }

    #[test]
    fn audio_suffix_prefers_container_and_lowercases() {
        assert_eq!(audio_suffix(&Some("mp3".to_owned()), "/a/b.flac"), "mp3");
        assert_eq!(audio_suffix(&Some(".FLAC".to_owned()), "/a/b.mp3"), "flac");
        assert_eq!(audio_suffix(&None, "/a/b.MP3"), "mp3");
        assert_eq!(audio_suffix(&Some(String::new()), "/a/b.opus"), "opus");
        assert_eq!(audio_suffix(&None, "/a/noext"), "");
        assert_eq!(audio_suffix(&Some("   ".to_owned()), "/a/b.ogg"), "ogg");
    }

    #[test]
    fn duration_seconds_floors_ticks_and_clamps_negative() {
        assert_eq!(duration_seconds(Some(123_456_789)), 12);
        assert_eq!(duration_seconds(Some(10_000_000)), 1);
        assert_eq!(duration_seconds(None), 0);
        assert_eq!(duration_seconds(Some(-5)), 0);
    }

    #[test]
    fn parse_prefixed_id_requires_positive_decimal_and_prefix() {
        assert_eq!(parse_prefixed_id("tr-42", "tr-"), Some(42));
        assert_eq!(parse_prefixed_id("al-7", "al-"), Some(7));
        assert_eq!(parse_prefixed_id("tr-0", "tr-"), None);
        assert_eq!(parse_prefixed_id("tr--1", "tr-"), None);
        assert_eq!(parse_prefixed_id("tr-+1", "tr-"), None);
        assert_eq!(parse_prefixed_id("tr- 1", "tr-"), None);
        assert_eq!(parse_prefixed_id("tr-abc", "tr-"), None);
        assert_eq!(parse_prefixed_id("al-42", "tr-"), None);
        assert_eq!(parse_prefixed_id("tr-9223372036854775808", "tr-"), None);
        assert_eq!(
            parse_prefixed_id("tr-9223372036854775807", "tr-"),
            Some(i64::MAX)
        );
    }
}
