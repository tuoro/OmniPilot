//! Audiobookshelf JSON DTO 构建（用户、媒体库、条目、章节、音轨、进度与播放会话）。
//!
//! 所有 DTO 只输出相对路径与文件名（basename），绝不包含宿主绝对路径；元数据字段
//! 缺失时使用 ABS 风格的默认值（空字符串 / null）。

use std::path::Path;

use omni_storage::{AudiobookProgress, EmbyUser, LibraryItem, LibraryRoot, MediaStreamType};
use serde_json::{Map, Value, json};

use crate::util::{basename, chapter_json, optional_ticks_to_secs, relativize_path};

/// 章节/媒体元数据中作者字段：优先 `album_artist`，其次 `artist`。
pub(crate) fn book_author(item: &LibraryItem) -> &str {
    item.album_artist
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            item.artist
                .as_deref()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or("")
}

/// 把 `genre` 字符串拆分为流派数组（逗号/分号分隔）。
fn book_genres(item: &LibraryItem) -> Vec<String> {
    let Some(raw) = item.genre.as_deref() else {
        return Vec::new();
    };
    raw.split([',', ';'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// 媒体扩展名（小写、无点）：优先 `container`，否则取路径扩展名。
fn extension_for(item: &LibraryItem, path: &str) -> String {
    if let Some(container) = item
        .container
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return container.trim_start_matches('.').to_ascii_lowercase();
    }
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

/// 首个音频流的编码名（若存在且非空）。
fn audio_codec(item: &LibraryItem) -> Option<String> {
    item.media_streams
        .iter()
        .find(|stream| stream.stream_type == MediaStreamType::Audio)
        .map(|stream| stream.codec.clone())
        .filter(|codec| !codec.trim().is_empty())
}

/// 音频码率：存储层为 kbps，ABS 的 `bitRate` 使用 bps。
fn audio_bit_rate(item: &LibraryItem) -> Option<i64> {
    item.bitrate_kbps.map(|kbps| kbps.saturating_mul(1000))
}

/// `media.metadata` 对象。
pub(crate) fn metadata_json(item: &LibraryItem) -> Value {
    json!({
        "title": item.title,
        "author": book_author(item),
        "narrator": item.narrator.as_deref().unwrap_or(""),
        "description": item.overview.as_deref().unwrap_or(""),
        "publishedYear": item.year,
        "genres": book_genres(item),
    })
}

/// 媒体进度对象（`mediaProgress` / `userMediaProgress` 共用）。
pub(crate) fn progress_json(progress: &AudiobookProgress) -> Value {
    json!({
        "id": progress.item_id.to_string(),
        "userId": progress.user_id.to_string(),
        "libraryItemId": progress.item_id.to_string(),
        "episodeId": Value::Null,
        "mediaItemId": progress.item_id.to_string(),
        "mediaItemType": "book",
        "duration": progress.duration_secs,
        "progress": progress.progress,
        "currentTime": progress.current_time_secs,
        "isFinished": progress.is_finished,
        "lastUpdate": progress.last_update_ms,
    })
}

/// `audioFiles` 数组的单个元素（单文件条目自身或子 Audio 条目）。
fn audio_file_json(index: usize, item: &LibraryItem, path: &str) -> Value {
    let ext = extension_for(item, path);
    let mut map = Map::new();
    map.insert("ino".to_owned(), json!(index));
    map.insert("filename".to_owned(), json!(basename(path)));
    map.insert(
        "mimeType".to_owned(),
        json!(omni_emby::media_content_type(&ext)),
    );
    map.insert("ext".to_owned(), json!(ext));
    map.insert(
        "duration".to_owned(),
        json!(optional_ticks_to_secs(item.duration_ticks)),
    );
    map.insert("size".to_owned(), json!(item.file_size.unwrap_or(0)));
    if let Some(codec) = audio_codec(item) {
        map.insert("codec".to_owned(), json!(codec));
    }
    if let Some(bit_rate) = audio_bit_rate(item) {
        map.insert("bitRate".to_owned(), json!(bit_rate));
    }
    Value::Object(map)
}

/// 一条音轨（媒体 `tracks` 与播放会话 `audioTracks` 共用）。
struct TrackInfo {
    index: usize,
    start: f64,
    duration: f64,
    title: String,
    content_url: String,
    mime: &'static str,
    codec: Option<String>,
    bit_rate: Option<i64>,
}

impl TrackInfo {
    /// 序列化音轨；`start_key` 为 `start`（媒体 tracks）或 `startOffset`（播放会话）。
    fn to_json(&self, start_key: &str) -> Value {
        let mut map = Map::new();
        map.insert("index".to_owned(), json!(self.index));
        map.insert(start_key.to_owned(), json!(self.start));
        map.insert("duration".to_owned(), json!(self.duration));
        map.insert("title".to_owned(), json!(self.title));
        map.insert("contentUrl".to_owned(), json!(self.content_url));
        map.insert("mimeType".to_owned(), json!(self.mime));
        if let Some(codec) = &self.codec {
            map.insert("codec".to_owned(), json!(codec));
        }
        if let Some(bit_rate) = self.bit_rate {
            map.insert("bitRate".to_owned(), json!(bit_rate));
        }
        Value::Object(map)
    }
}

/// 计算整本书的音轨列表。
///
/// 单文件条目（无子 Audio 条目）只有 `ino = 0` 的一条音轨；多文件条目的音轨
/// `index` 即排序后的子条目下标，`start` 为之前所有音轨时长之和（秒）。
fn book_tracks(item: &LibraryItem, children: &[LibraryItem]) -> Vec<TrackInfo> {
    if children.is_empty() {
        let ext = extension_for(item, &item.path);
        return vec![TrackInfo {
            index: 0,
            start: 0.0,
            duration: optional_ticks_to_secs(item.duration_ticks),
            title: item.title.clone(),
            content_url: format!("/api/items/{}/file/0", item.id),
            mime: omni_emby::media_content_type(&ext),
            codec: audio_codec(item),
            bit_rate: audio_bit_rate(item),
        }];
    }
    let mut start = 0.0_f64;
    let mut tracks = Vec::with_capacity(children.len());
    for (index, child) in children.iter().enumerate() {
        let duration = optional_ticks_to_secs(child.duration_ticks);
        let ext = extension_for(child, &child.path);
        tracks.push(TrackInfo {
            index,
            start,
            duration,
            title: child.title.clone(),
            content_url: format!("/api/items/{}/file/{index}", item.id),
            mime: omni_emby::media_content_type(&ext),
            codec: audio_codec(child),
            bit_rate: audio_bit_rate(child),
        });
        start += duration;
    }
    tracks
}

/// `media` 对象：`full = false` 只含 metadata/duration/numTracks/numChapters；
/// `full = true` 额外包含 chapters/audioFiles/tracks。
pub(crate) fn book_media_json(item: &LibraryItem, children: &[LibraryItem], full: bool) -> Value {
    let duration = optional_ticks_to_secs(item.duration_ticks);
    let tracks = book_tracks(item, children);
    let mut map = Map::new();
    map.insert("metadata".to_owned(), metadata_json(item));
    map.insert("duration".to_owned(), json!(duration));
    map.insert("numTracks".to_owned(), json!(tracks.len()));
    map.insert("numChapters".to_owned(), json!(item.chapters.len()));
    if full {
        map.insert(
            "chapters".to_owned(),
            json!(chapter_json(&item.chapters, duration)),
        );
        let audio_files: Vec<Value> = if children.is_empty() {
            vec![audio_file_json(0, item, &item.path)]
        } else {
            children
                .iter()
                .enumerate()
                .map(|(index, child)| audio_file_json(index, child, &child.path))
                .collect()
        };
        map.insert("audioFiles".to_owned(), json!(audio_files));
        let track_values: Vec<Value> = tracks.iter().map(|track| track.to_json("start")).collect();
        map.insert("tracks".to_owned(), json!(track_values));
    }
    Value::Object(map)
}

/// 展开后的媒体库条目（`LibraryItemExpanded`）。
///
/// `include_progress` 为真时才输出 `userMediaProgress`（无进度时为 `null`）。
/// `path`/`relPath` 永远是相对根目录的路径，绝不输出宿主绝对路径。
pub(crate) fn item_expanded_json(
    item: &LibraryItem,
    root: &LibraryRoot,
    children: &[LibraryItem],
    progress: Option<&AudiobookProgress>,
    include_progress: bool,
    full: bool,
) -> Value {
    let relative = relativize_path(&root.path, &item.path, &item.title);
    let mut map = Map::new();
    map.insert("id".to_owned(), json!(item.id.to_string()));
    map.insert("ino".to_owned(), json!(item.id.to_string()));
    map.insert("libraryId".to_owned(), json!(root.id.to_string()));
    map.insert("folderId".to_owned(), json!(root.id.to_string()));
    map.insert("path".to_owned(), json!(relative));
    map.insert("relPath".to_owned(), json!(relative));
    map.insert("mediaType".to_owned(), json!("book"));
    map.insert("media".to_owned(), book_media_json(item, children, full));
    map.insert("tags".to_owned(), json!(Vec::<String>::new()));
    map.insert(
        "addedAt".to_owned(),
        json!(item.created_at.saturating_mul(1000)),
    );
    map.insert(
        "updatedAt".to_owned(),
        json!(item.updated_at.saturating_mul(1000)),
    );
    map.insert("isMissing".to_owned(), json!(false));
    map.insert("isInvalid".to_owned(), json!(false));
    if include_progress {
        map.insert(
            "userMediaProgress".to_owned(),
            progress.map(progress_json).unwrap_or(Value::Null),
        );
    }
    Value::Object(map)
}

/// 用户对象（登录 / `/api/authorize` / `/api/me` 共用）。
///
/// `token` 只在登录响应中传入明文；其它端点传 `None` 输出 `null`。
/// `media_progress` 为已按启用有声书根过滤后的进度对象列表。
pub(crate) fn user_json(
    user: &EmbyUser,
    token: Option<&str>,
    media_progress: Option<&[Value]>,
) -> Value {
    let mut map = Map::new();
    map.insert("id".to_owned(), json!(user.id.to_string()));
    map.insert("username".to_owned(), json!(user.name));
    map.insert(
        "type".to_owned(),
        json!(if user.is_superuser { "admin" } else { "user" }),
    );
    map.insert(
        "token".to_owned(),
        match token {
            Some(value) => json!(value),
            None => Value::Null,
        },
    );
    map.insert("isActive".to_owned(), json!(user.is_active));
    map.insert(
        "permissions".to_owned(),
        json!({
            "download": true,
            "update": false,
            "delete": false,
            "upload": false,
            "accessAllLibraries": true,
            "accessAllTags": true,
            "accessExplicitContent": true,
        }),
    );
    if let Some(progress) = media_progress {
        map.insert("mediaProgress".to_owned(), json!(progress));
    }
    Value::Object(map)
}

/// 媒体库对象（绝不包含根目录路径）。
pub(crate) fn library_json(root: &LibraryRoot) -> Value {
    json!({
        "id": root.id.to_string(),
        "name": root.name,
        "displayName": root.name,
        "mediaType": "book",
        "provider": "local",
        "icon": "audiobookshelf",
        "settings": {},
        "folders": [],
    })
}

/// ABS `DirectPlay` 播放会话（`playMethod: 0`，零转码）。
pub(crate) fn playback_session_json(
    item: &LibraryItem,
    root: &LibraryRoot,
    children: &[LibraryItem],
    user: &EmbyUser,
    progress: Option<&AudiobookProgress>,
) -> Value {
    let duration = optional_ticks_to_secs(item.duration_ticks);
    let tracks = book_tracks(item, children);
    let audio_tracks: Vec<Value> = tracks
        .iter()
        .map(|track| track.to_json("startOffset"))
        .collect();
    let tracks_alias = audio_tracks.clone();
    let current_time = progress
        .map(|value| value.current_time_secs)
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
        .max(0.0);
    json!({
        "id": item.id.to_string(),
        "userId": user.id.to_string(),
        "libraryItemId": item.id.to_string(),
        "libraryId": root.id.to_string(),
        "episodeId": Value::Null,
        "mediaType": "book",
        "mediaMetadata": metadata_json(item),
        "chapters": chapter_json(&item.chapters, duration),
        "audioTracks": audio_tracks,
        "tracks": tracks_alias,
        "playMethod": 0,
        "currentTime": current_time,
        "duration": duration,
    })
}

#[cfg(test)]
mod tests {
    use omni_storage::{Chapter, LibraryItemType, Markers, MediaStream};

    use super::*;

    fn test_item(id: i64, item_type: LibraryItemType, title: &str, path: &str) -> LibraryItem {
        LibraryItem {
            id,
            root_id: 1,
            parent_id: None,
            item_type,
            title: title.to_owned(),
            sort_title: title.to_lowercase(),
            original_title: None,
            overview: Some("An overview".to_owned()),
            year: Some(2024),
            premiere_date: None,
            season_number: None,
            episode_number: None,
            tmdb_id: None,
            douban_id: None,
            imdb_id: None,
            path: path.to_owned(),
            is_strm: false,
            container: None,
            file_size: None,
            file_mtime: None,
            duration_ticks: Some(100_000_000),
            media_streams: Vec::new(),
            chapters: Vec::new(),
            markers: Markers::default(),
            markers_locked: false,
            metadata_locked: false,
            poster_path: None,
            backdrop_path: None,
            poster_url: None,
            backdrop_url: None,
            etag: None,
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
            artist: Some("Artist".to_owned()),
            album_artist: None,
            narrator: Some("Narrator".to_owned()),
            genre: Some("Fantasy, Adventure; Fantasy".to_owned()),
            bitrate_kbps: None,
            source_dev: None,
            source_ino: None,
            downloader_id: None,
            torrent_hash: None,
            missing_since: None,
        }
    }

    fn test_root() -> LibraryRoot {
        LibraryRoot {
            id: 1,
            name: "Audiobooks".to_owned(),
            kind: omni_storage::LibraryRootKind::Audiobooks,
            path: "/srv/books".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
            root_dev: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn test_user() -> EmbyUser {
        EmbyUser {
            id: 9,
            name: "alice".to_owned(),
            is_active: true,
            is_superuser: false,
            token_version: 1,
            avatar: None,
        }
    }

    #[test]
    fn metadata_prefers_album_artist_and_splits_genres() {
        let mut item = test_item(1, LibraryItemType::Audiobook, "Book", "/srv/books/Book.m4b");
        let metadata = metadata_json(&item);
        assert_eq!(metadata["author"], "Artist");
        assert_eq!(metadata["narrator"], "Narrator");
        assert_eq!(metadata["description"], "An overview");
        assert_eq!(metadata["publishedYear"], 2024);
        assert_eq!(
            metadata["genres"],
            json!(["Fantasy", "Adventure", "Fantasy"])
        );
        item.album_artist = Some("Album Artist".to_owned());
        assert_eq!(metadata_json(&item)["author"], "Album Artist");
        item.album_artist = Some("   ".to_owned());
        assert_eq!(metadata_json(&item)["author"], "Artist");
        item.artist = None;
        assert_eq!(metadata_json(&item)["author"], "");
    }

    #[test]
    fn single_file_book_has_one_audio_file_and_track_at_zero() {
        let mut item = test_item(5, LibraryItemType::Audiobook, "Solo", "/srv/books/Solo.m4b");
        item.container = Some("m4b".to_owned());
        item.file_size = Some(1024);
        item.duration_ticks = Some(90_000_000);
        item.media_streams = vec![MediaStream::new(0, MediaStreamType::Audio, "aac")];
        item.bitrate_kbps = Some(128);
        item.chapters = vec![Chapter {
            start_ticks: 0,
            end_ticks: Some(10_000_000),
            title: "Intro".to_owned(),
        }];
        let media = book_media_json(&item, &[], true);
        assert_eq!(media["duration"], 9.0);
        assert_eq!(media["numTracks"], 1);
        assert_eq!(media["numChapters"], 1);
        assert_eq!(media["audioFiles"][0]["ino"], 0);
        assert_eq!(media["audioFiles"][0]["filename"], "Solo.m4b");
        assert_eq!(media["audioFiles"][0]["ext"], "m4b");
        assert_eq!(media["audioFiles"][0]["mimeType"], "audio/mp4");
        assert_eq!(media["audioFiles"][0]["size"], 1024);
        assert_eq!(media["audioFiles"][0]["codec"], "aac");
        assert_eq!(media["audioFiles"][0]["bitRate"], 128000);
        assert_eq!(media["tracks"][0]["index"], 0);
        assert_eq!(media["tracks"][0]["start"], 0.0);
        assert_eq!(media["tracks"][0]["duration"], 9.0);
        assert_eq!(media["tracks"][0]["title"], "Solo");
        assert_eq!(media["tracks"][0]["contentUrl"], "/api/items/5/file/0");
        assert_eq!(media["chapters"][0]["end"], 1.0);
        // 极简列表 DTO 不包含章节/音轨/音频文件。
        let minimal = book_media_json(&item, &[], false);
        assert!(minimal.get("chapters").is_none());
        assert!(minimal.get("tracks").is_none());
        assert!(minimal.get("audioFiles").is_none());
        assert_eq!(minimal["numTracks"], 1);
    }

    #[test]
    fn multi_file_book_offsets_tracks_by_prior_durations() {
        let mut parent = test_item(10, LibraryItemType::Audiobook, "Saga", "/srv/books/Saga");
        parent.duration_ticks = Some(300_000_000);
        let mut first = test_item(
            11,
            LibraryItemType::Audio,
            "Part 1",
            "/srv/books/Saga/01.mp3",
        );
        first.parent_id = Some(10);
        first.container = Some("mp3".to_owned());
        first.duration_ticks = Some(100_000_000);
        first.season_number = Some(1);
        first.episode_number = Some(1);
        let mut second = test_item(
            12,
            LibraryItemType::Audio,
            "Part 2",
            "/srv/books/Saga/02.mp3",
        );
        second.parent_id = Some(10);
        second.container = Some("mp3".to_owned());
        second.duration_ticks = Some(200_000_000);
        second.season_number = Some(1);
        second.episode_number = Some(2);
        let children = vec![first, second];
        let media = book_media_json(&parent, &children, true);
        assert_eq!(media["numTracks"], 2);
        assert_eq!(media["tracks"][0]["start"], 0.0);
        assert_eq!(media["tracks"][1]["start"], 10.0);
        assert_eq!(media["tracks"][1]["duration"], 20.0);
        assert_eq!(media["tracks"][1]["title"], "Part 2");
        assert_eq!(media["tracks"][1]["contentUrl"], "/api/items/10/file/1");
        assert_eq!(media["audioFiles"][1]["ino"], 1);
        assert_eq!(media["audioFiles"][1]["filename"], "02.mp3");
        assert_eq!(media["audioFiles"][1]["ext"], "mp3");
        assert_eq!(media["audioFiles"][1]["mimeType"], "audio/mpeg");

        let session = playback_session_json(&parent, &test_root(), &children, &test_user(), None);
        assert_eq!(session["playMethod"], 0);
        assert_eq!(session["currentTime"], 0.0);
        assert_eq!(session["duration"], 30.0);
        assert_eq!(session["audioTracks"][1]["index"], 1);
        assert_eq!(session["audioTracks"][1]["startOffset"], 10.0);
        assert_eq!(session["tracks"][1]["startOffset"], 10.0);
        assert_eq!(session["userId"], "9");
        assert_eq!(session["libraryItemId"], "10");
        assert_eq!(session["mediaType"], "book");
        assert_eq!(session["mediaMetadata"]["title"], "Saga");
        assert_eq!(session["episodeId"], Value::Null);
    }

    #[test]
    fn expanded_item_uses_relative_path_and_optional_progress() {
        let item = test_item(
            7,
            LibraryItemType::Audiobook,
            "Book",
            "/srv/books/Author/Book.m4b",
        );
        let root = test_root();
        let without = item_expanded_json(&item, &root, &[], None, false, false);
        assert_eq!(without["path"], "Author/Book.m4b");
        assert_eq!(without["relPath"], "Author/Book.m4b");
        assert_eq!(without["libraryId"], "1");
        assert_eq!(without["mediaType"], "book");
        assert!(without.get("userMediaProgress").is_none());
        assert!(!without.to_string().contains("/srv/books"));
        let progress = AudiobookProgress {
            user_id: 9,
            item_id: 7,
            current_time_secs: 30.0,
            duration_secs: 100.0,
            progress: 0.3,
            is_finished: false,
            last_update_ms: 1_234,
        };
        let with = item_expanded_json(&item, &root, &[], Some(&progress), true, true);
        assert_eq!(with["userMediaProgress"]["id"], "7");
        assert_eq!(with["userMediaProgress"]["currentTime"], 30.0);
        assert_eq!(with["userMediaProgress"]["progress"], 0.3);
        let null_progress = item_expanded_json(&item, &root, &[], None, true, true);
        assert_eq!(null_progress["userMediaProgress"], Value::Null);
        // 根目录外的路径只暴露 basename。
        let outside = test_item(8, LibraryItemType::Audiobook, "Book", "/etc/passwd");
        let dto = item_expanded_json(&outside, &root, &[], None, false, false);
        assert_eq!(dto["path"], "passwd");
        assert!(!dto.to_string().contains("/etc"));
    }

    #[test]
    fn library_and_user_json_have_abs_shapes_without_secrets() {
        let library = library_json(&test_root());
        assert_eq!(library["id"], "1");
        assert_eq!(library["displayName"], "Audiobooks");
        assert_eq!(library["mediaType"], "book");
        assert_eq!(library["provider"], "local");
        assert_eq!(library["icon"], "audiobookshelf");
        assert_eq!(library["folders"], json!([]));
        assert!(!library.to_string().contains("/srv/books"));

        let user = user_json(&test_user(), Some("plain-token"), None);
        assert_eq!(user["id"], "9");
        assert_eq!(user["username"], "alice");
        assert_eq!(user["type"], "user");
        assert_eq!(user["token"], "plain-token");
        assert_eq!(user["isActive"], true);
        assert_eq!(user["permissions"]["download"], true);
        assert_eq!(user["permissions"]["upload"], false);
        assert_eq!(user["permissions"]["accessAllLibraries"], true);
        let without_token = user_json(&test_user(), None, None);
        assert_eq!(without_token["token"], Value::Null);
        let mut admin = test_user();
        admin.is_superuser = true;
        assert_eq!(user_json(&admin, None, None)["type"], "admin");
    }
}
