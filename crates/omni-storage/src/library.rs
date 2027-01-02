//! Phase 8A 媒体库存储层：根目录、媒体条目、用户播放状态与 Emby 会话。
//!
//! 所有 SQL 均使用参数绑定；Emby 会话令牌只持久化 SHA-256 摘要，明文令牌仅在
//! 签发瞬间返回一次。条目级 JSON 字段（媒体流/章节/标记）以强类型结构透明读写。

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlx::QueryBuilder;
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::vault::CredentialVault;

/// Emby 会话默认有效期（30 天）。
pub const DEFAULT_EMBY_SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;

const ROOT_COLUMNS: &str = "id, name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, root_dev, created_at, updated_at";
const ITEM_COLUMNS: &str = "id, root_id, parent_id, item_type, title, sort_title, original_title, overview, year, premiere_date, season_number, episode_number, tmdb_id, douban_id, imdb_id, path, is_strm, container, file_size, file_mtime, duration_ticks, media_streams_json, chapters_json, markers_json, markers_locked, metadata_locked, poster_path, backdrop_path, poster_url, backdrop_url, etag, created_at, updated_at, artist, album_artist, narrator, genre, bitrate_kbps, source_dev, source_ino, downloader_id, torrent_hash, missing_since";
const ITEM_COLUMNS_S: &str = "s.id, s.root_id, s.parent_id, s.item_type, s.title, s.sort_title, s.original_title, s.overview, s.year, s.premiere_date, s.season_number, s.episode_number, s.tmdb_id, s.douban_id, s.imdb_id, s.path, s.is_strm, s.container, s.file_size, s.file_mtime, s.duration_ticks, s.media_streams_json, s.chapters_json, s.markers_json, s.markers_locked, s.metadata_locked, s.poster_path, s.backdrop_path, s.poster_url, s.backdrop_url, s.etag, s.created_at, s.updated_at, s.artist, s.album_artist, s.narrator, s.genre, s.bitrate_kbps, s.source_dev, s.source_ino, s.downloader_id, s.torrent_hash, s.missing_since";
const SESSION_COLUMNS: &str = "id, user_id, token_hash, token_version, client_name, device_id, device_name, created_at, last_active_at, expires_at";

/// 播放器可见性条件：`Series`/`Season` 必须至少有一个活跃（未失联）的 `Episode` 叶子后代，
/// 避免整剧失联后仍向播放器暴露空壳容器。
const VISIBLE_CONTAINER_FILTER: &str = " AND (item_type NOT IN ('Series', 'Season') OR EXISTS (SELECT 1 FROM library_items AS leaf WHERE leaf.missing_since IS NULL AND leaf.item_type = 'Episode' AND (leaf.parent_id = library_items.id OR leaf.parent_id IN (SELECT s.id FROM library_items AS s WHERE s.parent_id = library_items.id))))";

/// 媒体库根目录类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LibraryRootKind {
    /// 电影库。
    Movies,
    /// 剧集库。
    TvShows,
    /// 混合影视根（电影 + 剧集混放，扫描时逐文件分类）。
    Mixed,
    /// 音乐库。
    Music,
    /// 有声书库。
    Audiobooks,
}

impl LibraryRootKind {
    /// 数据库与 API 使用的稳定字符串形式。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movies => "movies",
            Self::TvShows => "tvshows",
            Self::Mixed => "mixed",
            Self::Music => "music",
            Self::Audiobooks => "audiobooks",
        }
    }

    /// 从稳定字符串解析根目录类型。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "movies" => Some(Self::Movies),
            "tvshows" => Some(Self::TvShows),
            "mixed" => Some(Self::Mixed),
            "music" => Some(Self::Music),
            "audiobooks" => Some(Self::Audiobooks),
            _ => None,
        }
    }
}

/// 媒体库根目录记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LibraryRoot {
    /// 自增主键。
    pub id: i64,
    /// 展示名称。
    pub name: String,
    /// 根目录类型。
    pub kind: LibraryRootKind,
    /// 规范化后的根目录绝对路径。
    pub path: String,
    /// 是否允许扫描与播放 `.strm`。
    pub strm_enabled: bool,
    /// `.strm` 允许的主机白名单（小写主机名；空列表 fail-closed 拒绝全部目标，
    /// 只有显式包含 `"*"` 才放行任意 `http`/`https` 主机）。
    pub strm_allowed_hosts: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 根目录挂载设备号（Unix `st_dev`，PR B 掉盘熔断预留）。
    pub root_dev: Option<i64>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 更新时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建媒体库根目录的输入。
#[derive(Debug, Clone)]
pub struct NewLibraryRoot {
    /// 展示名称。
    pub name: String,
    /// 根目录类型。
    pub kind: LibraryRootKind,
    /// 根目录绝对路径。
    pub path: String,
    /// 是否允许 `.strm`。
    pub strm_enabled: bool,
    /// `.strm` 主机白名单。
    pub strm_allowed_hosts: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
}

/// 媒体库根目录部分更新补丁；`None` 表示保持原值。
#[derive(Debug, Clone, Default)]
pub struct LibraryRootPatch {
    /// 新名称。
    pub name: Option<String>,
    /// 新类型。
    pub kind: Option<LibraryRootKind>,
    /// 新路径。
    pub path: Option<String>,
    /// 新 `.strm` 开关。
    pub strm_enabled: Option<bool>,
    /// 新主机白名单。
    pub strm_allowed_hosts: Option<Vec<String>>,
    /// 新启用状态。
    pub enabled: Option<bool>,
}

/// 媒体条目类型（与 Emby `Type` 字段一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LibraryItemType {
    /// 电影。
    Movie,
    /// 剧集。
    Series,
    /// 季。
    Season,
    /// 单集。
    Episode,
    /// 音乐专辑。
    MusicAlbum,
    /// 音频曲目。
    Audio,
    /// 有声书（单文件或包含多个音频曲目的目录容器）。
    Audiobook,
}

impl LibraryItemType {
    /// 数据库与 Emby 使用的稳定字符串形式。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "Movie",
            Self::Series => "Series",
            Self::Season => "Season",
            Self::Episode => "Episode",
            Self::MusicAlbum => "MusicAlbum",
            Self::Audio => "Audio",
            Self::Audiobook => "Audiobook",
        }
    }

    /// 从稳定字符串解析条目类型。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "Movie" => Some(Self::Movie),
            "Series" => Some(Self::Series),
            "Season" => Some(Self::Season),
            "Episode" => Some(Self::Episode),
            "MusicAlbum" => Some(Self::MusicAlbum),
            "Audio" => Some(Self::Audio),
            "Audiobook" => Some(Self::Audiobook),
            _ => None,
        }
    }
}

/// 媒体流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum MediaStreamType {
    /// 视频流。
    #[default]
    Video,
    /// 音频流。
    Audio,
    /// 字幕流。
    Subtitle,
}

impl MediaStreamType {
    /// 稳定字符串形式（`Video` / `Audio` / `Subtitle`）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Subtitle => "Subtitle",
        }
    }
}

/// 单个媒体流（容器探测或外挂字幕发现结果）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaStream {
    /// 流索引（从 0 开始，容器内流与后续外挂字幕统一编号）。
    pub index: i64,
    /// 流类型。
    pub stream_type: MediaStreamType,
    /// 编码名（`h264` / `hevc` / `aac` / `ass` 等）。
    pub codec: String,
    /// 语言标签（如 `zh` / `eng` / `jpn`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// 流标题。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 视频宽度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    /// 视频高度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    /// 音频声道数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<i64>,
    /// 音频采样率（Hz）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<i64>,
    /// 位深。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<i64>,
    /// 是否默认流。
    #[serde(default)]
    pub is_default: bool,
    /// 是否强制字幕。
    #[serde(default)]
    pub is_forced: bool,
    /// 是否外挂字幕。
    #[serde(default)]
    pub is_external: bool,
    /// 视频动态范围（`SDR` / `HDR10` / `HLG` / `DOVI`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_range: Option<String>,
    /// 视频动态范围类型（`SDR` / `HDR10` / `HLG` / `DOVI`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_range_type: Option<String>,
    /// Dolby Vision 配置档（如 5 / 8）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dv_profile: Option<i64>,
    /// 外挂字幕绝对路径（仅 `is_external` 为真时存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_path: Option<String>,
    /// 字幕格式（`ass` / `ssa` / `srt` / `vtt` / `sup` / `pgssub` 等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle_format: Option<String>,
}

impl MediaStream {
    /// 以最小必填字段构造媒体流，其余字段使用默认值。
    #[must_use]
    pub fn new(index: i64, stream_type: MediaStreamType, codec: impl Into<String>) -> Self {
        Self {
            index,
            stream_type,
            codec: codec.into(),
            language: None,
            title: None,
            width: None,
            height: None,
            channels: None,
            sample_rate: None,
            bit_depth: None,
            is_default: false,
            is_forced: false,
            is_external: false,
            video_range: None,
            video_range_type: None,
            dv_profile: None,
            external_path: None,
            subtitle_format: None,
        }
    }
}

/// 章节信息（时间单位为 100ns ticks）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    /// 章节开始（ticks）。
    pub start_ticks: i64,
    /// 章节结束（ticks，可空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ticks: Option<i64>,
    /// 章节名称。
    pub title: String,
}

/// 标准片头片尾标记（毫秒槽位，可由外部插件/工具写入）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Markers {
    /// 片头开始（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro_start_ms: Option<u64>,
    /// 片头结束（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intro_end_ms: Option<u64>,
    /// 片尾开始（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_start_ms: Option<u64>,
}

/// 媒体库条目记录。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LibraryItem {
    /// 自增主键。
    pub id: i64,
    /// 所属根目录。
    pub root_id: i64,
    /// 父条目（剧集/季/专辑）。
    pub parent_id: Option<i64>,
    /// 条目类型。
    pub item_type: LibraryItemType,
    /// 标题。
    pub title: String,
    /// 排序标题。
    pub sort_title: String,
    /// 原始标题。
    pub original_title: Option<String>,
    /// 简介。
    pub overview: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 首映日期（ISO 字符串）。
    pub premiere_date: Option<String>,
    /// 季号（剧集为季号，音频为碟号）。
    pub season_number: Option<i64>,
    /// 集号（剧集为集号，音频为音轨号）。
    pub episode_number: Option<i64>,
    /// TMDB ID。
    pub tmdb_id: Option<String>,
    /// 豆瓣 ID。
    pub douban_id: Option<String>,
    /// IMDb ID。
    pub imdb_id: Option<String>,
    /// 本地文件或目录绝对路径。
    pub path: String,
    /// 是否 `.strm` 条目。
    pub is_strm: bool,
    /// 容器扩展名（小写）。
    pub container: Option<String>,
    /// 文件大小（字节）。
    pub file_size: Option<i64>,
    /// 文件修改时间（Unix 秒）。
    pub file_mtime: Option<i64>,
    /// 时长（100ns ticks）。
    pub duration_ticks: Option<i64>,
    /// 媒体流列表。
    pub media_streams: Vec<MediaStream>,
    /// 原始章节列表。
    pub chapters: Vec<Chapter>,
    /// 标准标记（片头/片尾毫秒槽位）。
    pub markers: Markers,
    /// 标记是否已被管理员显式锁定（`PATCH /library/items/{id}/markers` 后置真；
    /// 锁定时扫描器不得覆盖 `markers`）。
    pub markers_locked: bool,
    /// 元数据是否被手动识别/托管刮削锁定（锁定时扫描器与自动刮削不得覆盖元数据列）。
    pub metadata_locked: bool,
    /// 本地海报绝对路径。
    pub poster_path: Option<String>,
    /// 本地背景图绝对路径。
    pub backdrop_path: Option<String>,
    /// 远程海报 URL（仅限受信任的 TMDB 图片域名）。
    pub poster_url: Option<String>,
    /// 远程背景图 URL。
    pub backdrop_url: Option<String>,
    /// 内容 ETag（用于图片/条目缓存标识）。
    pub etag: Option<String>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 更新时间（Unix 秒）；更新时保证单调递增以支持增量同步。
    pub updated_at: i64,
    /// 艺术家（音乐曲目/有声书作者）。
    pub artist: Option<String>,
    /// 专辑艺术家（有声书作者优先取此字段）。
    pub album_artist: Option<String>,
    /// 有声书朗读者。
    pub narrator: Option<String>,
    /// 流派。
    pub genre: Option<String>,
    /// 音频码率（kbps）。
    pub bitrate_kbps: Option<i64>,
    /// 源文件设备号（Unix `st_dev`，同盘挪动无损继承）。
    pub source_dev: Option<i64>,
    /// 源文件 inode 号（Unix `st_ino`）。
    pub source_ino: Option<i64>,
    /// 下载器 ID（PR B 预留）。
    pub downloader_id: Option<i64>,
    /// 种子哈希（PR B 预留）。
    pub torrent_hash: Option<String>,
    /// 失联起始时间（Unix 秒，PR B 预留）。
    pub missing_since: Option<i64>,
}

/// 新增或覆盖媒体条目的输入（按 `root_id + path` 唯一）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewLibraryItem {
    /// 所属根目录。
    pub root_id: i64,
    /// 父条目。
    pub parent_id: Option<i64>,
    /// 条目类型。
    pub item_type: LibraryItemType,
    /// 标题。
    pub title: String,
    /// 排序标题。
    pub sort_title: String,
    /// 原始标题。
    pub original_title: Option<String>,
    /// 简介。
    pub overview: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 首映日期。
    pub premiere_date: Option<String>,
    /// 季号。
    pub season_number: Option<i64>,
    /// 集号。
    pub episode_number: Option<i64>,
    /// TMDB ID。
    pub tmdb_id: Option<String>,
    /// 豆瓣 ID。
    pub douban_id: Option<String>,
    /// IMDb ID。
    pub imdb_id: Option<String>,
    /// 本地路径。
    pub path: String,
    /// 是否 `.strm`。
    pub is_strm: bool,
    /// 容器扩展名。
    pub container: Option<String>,
    /// 文件大小。
    pub file_size: Option<i64>,
    /// 文件修改时间。
    pub file_mtime: Option<i64>,
    /// 时长（ticks）。
    pub duration_ticks: Option<i64>,
    /// 媒体流。
    pub media_streams: Vec<MediaStream>,
    /// 章节。
    pub chapters: Vec<Chapter>,
    /// 标记。
    pub markers: Markers,
    /// 元数据锁定标记（手动识别/托管刮削置真）。
    pub metadata_locked: bool,
    /// 本地海报路径。
    pub poster_path: Option<String>,
    /// 本地背景图路径。
    pub backdrop_path: Option<String>,
    /// 远程海报 URL。
    pub poster_url: Option<String>,
    /// 远程背景图 URL。
    pub backdrop_url: Option<String>,
    /// ETag。
    pub etag: Option<String>,
    /// 艺术家。
    pub artist: Option<String>,
    /// 专辑艺术家。
    pub album_artist: Option<String>,
    /// 有声书朗读者。
    pub narrator: Option<String>,
    /// 流派。
    pub genre: Option<String>,
    /// 音频码率（kbps）。
    pub bitrate_kbps: Option<i64>,
    /// 源文件设备号（Unix `st_dev`）。
    pub source_dev: Option<i64>,
    /// 源文件 inode 号（Unix `st_ino`）。
    pub source_ino: Option<i64>,
    /// 下载器 ID（PR B 预留）。
    pub downloader_id: Option<i64>,
    /// 种子哈希（PR B 预留）。
    pub torrent_hash: Option<String>,
    /// 失联起始时间（Unix 秒，PR B 预留）。
    pub missing_since: Option<i64>,
}

impl NewLibraryItem {
    /// 以最小必填字段构造草稿，其余字段为空/默认。
    #[must_use]
    pub fn new(
        root_id: i64,
        item_type: LibraryItemType,
        title: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        let title = title.into();
        let sort_title = title.trim().to_lowercase();
        Self {
            root_id,
            parent_id: None,
            item_type,
            title,
            sort_title,
            original_title: None,
            overview: None,
            year: None,
            premiere_date: None,
            season_number: None,
            episode_number: None,
            tmdb_id: None,
            douban_id: None,
            imdb_id: None,
            path: path.into(),
            is_strm: false,
            container: None,
            file_size: None,
            file_mtime: None,
            duration_ticks: None,
            media_streams: Vec::new(),
            chapters: Vec::new(),
            markers: Markers::default(),
            metadata_locked: false,
            poster_path: None,
            backdrop_path: None,
            poster_url: None,
            backdrop_url: None,
            etag: None,
            artist: None,
            album_artist: None,
            narrator: None,
            genre: None,
            bitrate_kbps: None,
            source_dev: None,
            source_ino: None,
            downloader_id: None,
            torrent_hash: None,
            missing_since: None,
        }
    }

    fn to_item(&self, id: i64, created_at: i64, updated_at: i64) -> LibraryItem {
        LibraryItem {
            id,
            root_id: self.root_id,
            parent_id: self.parent_id,
            item_type: self.item_type,
            title: self.title.clone(),
            sort_title: self.sort_title.clone(),
            original_title: self.original_title.clone(),
            overview: self.overview.clone(),
            year: self.year,
            premiere_date: self.premiere_date.clone(),
            season_number: self.season_number,
            episode_number: self.episode_number,
            tmdb_id: self.tmdb_id.clone(),
            douban_id: self.douban_id.clone(),
            imdb_id: self.imdb_id.clone(),
            path: self.path.clone(),
            is_strm: self.is_strm,
            container: self.container.clone(),
            file_size: self.file_size,
            file_mtime: self.file_mtime,
            duration_ticks: self.duration_ticks,
            media_streams: self.media_streams.clone(),
            chapters: self.chapters.clone(),
            markers: self.markers,
            markers_locked: false,
            metadata_locked: self.metadata_locked,
            poster_path: self.poster_path.clone(),
            backdrop_path: self.backdrop_path.clone(),
            poster_url: self.poster_url.clone(),
            backdrop_url: self.backdrop_url.clone(),
            etag: self.etag.clone(),
            created_at,
            updated_at,
            artist: self.artist.clone(),
            album_artist: self.album_artist.clone(),
            narrator: self.narrator.clone(),
            genre: self.genre.clone(),
            bitrate_kbps: self.bitrate_kbps,
            source_dev: self.source_dev,
            source_ino: self.source_ino,
            downloader_id: self.downloader_id,
            torrent_hash: self.torrent_hash.clone(),
            missing_since: self.missing_since,
        }
    }
}

/// 手动识别 / 托管刮削写入条目的元数据更新（含锁定标记）。
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryIdentityUpdate {
    /// 父条目（剧集为虚拟季 ID；电影为 `None`）。
    pub parent_id: Option<i64>,
    /// 条目类型（`Movie` 或 `Episode`）。
    pub item_type: LibraryItemType,
    /// 标题。
    pub title: String,
    /// 排序标题。
    pub sort_title: String,
    /// 原始标题。
    pub original_title: Option<String>,
    /// 简介。
    pub overview: Option<String>,
    /// 年份。
    pub year: Option<i64>,
    /// 首映日期。
    pub premiere_date: Option<String>,
    /// 季号。
    pub season_number: Option<i64>,
    /// 集号。
    pub episode_number: Option<i64>,
    /// TMDB ID。
    pub tmdb_id: Option<String>,
    /// IMDb ID。
    pub imdb_id: Option<String>,
    /// 本地海报路径（托管封面绝对路径）。
    pub poster_path: Option<String>,
    /// 本地背景图路径。
    pub backdrop_path: Option<String>,
    /// 远程海报 URL。
    pub poster_url: Option<String>,
    /// 远程背景图 URL。
    pub backdrop_url: Option<String>,
    /// 是否锁定元数据。
    pub metadata_locked: bool,
}

/// 条目排序字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibrarySort {
    /// 按排序标题。
    #[default]
    SortName,
    /// 按年份。
    ProductionYear,
    /// 按首映日期。
    PremiereDate,
    /// 按创建时间。
    DateCreated,
    /// 按更新时间。
    DateUpdated,
    /// 按集号/音轨号。
    IndexNumber,
}

/// 媒体条目查询过滤器。
#[derive(Debug, Clone, Default)]
pub struct LibraryItemFilter {
    /// 限定根目录集合；`None` 表示全部。
    pub root_ids: Option<Vec<i64>>,
    /// 父条目；`None` 表示不按父级过滤。
    pub parent_id: Option<i64>,
    /// 是否递归查询 `parent_id` 的所有后代。
    pub recursive: bool,
    /// 仅在 `parent_id` 为空时生效：只返回顶层条目（`parent_id IS NULL`）。
    pub top_level_only: bool,
    /// 限定条目类型；空表示全部。
    pub item_types: Vec<LibraryItemType>,
    /// 标题/元数据搜索关键字：匹配 `title`、`original_title`、`sort_title`、
    /// `artist`、`album_artist` 与 `narrator`（`LIKE`，`%`/`_` 已转义）。
    pub search: Option<String>,
    /// 仅返回 `updated_at >= min_updated_at` 的条目。
    pub min_updated_at: Option<i64>,
    /// 排序字段。
    pub sort_by: LibrarySort,
    /// 是否降序。
    pub descending: bool,
    /// 偏移量。
    pub offset: u64,
    /// 最大返回条数。
    pub limit: Option<u64>,
    /// 是否包含 `missing_since IS NOT NULL` 的失联条目（默认隐藏）。
    pub include_missing: bool,
}

/// 按类型统计的媒体条目数量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct LibraryCounts {
    /// 电影数量。
    pub movies: u64,
    /// 剧集数量。
    pub series: u64,
    /// 季数量。
    pub seasons: u64,
    /// 单集数量。
    pub episodes: u64,
    /// 专辑数量。
    pub music_albums: u64,
    /// 音频数量。
    pub audio: u64,
    /// 有声书数量。
    pub audiobooks: u64,
    /// 全部条目数量。
    pub total: u64,
}

/// 音乐艺术家聚合（启用 Music 根目录内 `MusicAlbum` 按展示名分组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicArtistSummary {
    /// 展示名：`album_artist` → `artist` → `"Unknown Artist"`（均 trim，空白视为缺失）。
    pub name: String,
    /// 该艺术家名下的专辑数量。
    pub album_count: i64,
    /// 代表封面专辑 ID（按专辑标题排序的第一张专辑）。
    pub cover_album_id: Option<i64>,
}

/// 音乐专辑条目 + 歌曲数量与总时长（SQL 聚合，不加载歌曲行）。
#[derive(Debug, Clone, PartialEq)]
pub struct MusicAlbumStats {
    /// 专辑条目。
    pub album: LibraryItem,
    /// 子歌曲数量（启用 Music 根目录内的 `Audio`）。
    pub song_count: i64,
    /// 子歌曲时长合计（秒；逐曲截断后求和，与 DTO 语义一致）。
    pub duration_seconds: i64,
}

/// 音乐歌曲条目 + 所属专辑（仅当父条目为启用 Music 根目录内的 `MusicAlbum`）。
#[derive(Debug, Clone, PartialEq)]
pub struct MusicSongEntry {
    /// 歌曲条目。
    pub song: LibraryItem,
    /// 所属专辑。
    pub album: Option<LibraryItem>,
}

/// `getAlbumList2` 的排序/来源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicAlbumListKind {
    /// `created_at DESC, id DESC`。
    Newest,
    /// 按专辑排序键、标题、ID 升序。
    AlphabeticalByName,
    /// 先按艺术家小写名，再按专辑排序键升序。
    AlphabeticalByArtist,
    /// 按用户最近播放历史（最多 1000 条）去重后的首次出现顺序。
    Recent {
        /// 用户 ID。
        user_id: i64,
    },
    /// SQL `ORDER BY RANDOM()`。
    Random,
    /// 按用户收藏顺序（`starred_at DESC, item_id ASC`）去重后的首次出现顺序。
    Starred {
        /// 用户 ID。
        user_id: i64,
    },
}

/// 专辑列表查询（过滤、排序与分页均在 SQL 内完成）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicAlbumListQuery<'a> {
    /// 启用 Music 根目录 ID 集合；空集合返回空结果。
    pub root_ids: &'a [i64],
    /// 排序/来源类型。
    pub kind: MusicAlbumListKind,
    /// `fromYear`（含）。
    pub from_year: Option<i64>,
    /// `toYear`（含）。
    pub to_year: Option<i64>,
    /// 已小写化的 `genre` 精确匹配值。
    pub genre_lowercase: Option<&'a str>,
    /// 页大小（`LIMIT`）。
    pub limit: u64,
    /// 页偏移（`OFFSET`）。
    pub offset: u64,
}

/// 媒体库仓储。
#[derive(Debug, Clone)]
pub struct LibraryRepo {
    pools: DbPools,
}

/// 批量 upsert 单个事务内的条目上限。
pub const LIBRARY_UPSERT_BATCH_SIZE: usize = 250;

/// Subsonic 合成艺术家 ID：`ar-` + SHA-256(展示名) 前 16 位小写十六进制。
#[must_use]
pub(crate) fn subsonic_artist_id(name: &str) -> String {
    let digest = sha256_hex(name.as_bytes());
    format!("ar-{}", &digest[..16])
}

/// 展示艺术家：专辑取 `album_artist` → `artist`，音频取 `artist` → `album_artist`，
/// 均使用完整 Unicode `trim()`，空白视为缺失，最终回退 `"Unknown Artist"`。
fn normalized_artist_display(
    item_type: LibraryItemType,
    album_artist: Option<&str>,
    artist: Option<&str>,
) -> String {
    let (primary, secondary) = if item_type == LibraryItemType::Audio {
        (artist, album_artist)
    } else {
        (album_artist, artist)
    };
    primary
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| secondary.map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or("Unknown Artist")
        .to_owned()
}

/// 写入 `library_items` 的五个 Rust 归一化列（完整 Unicode trim + to_lowercase）。
struct NormalizedColumns {
    artist_display: String,
    artist_id: String,
    title_lower: String,
    artist_lower: String,
    genres_lower: String,
}

/// 计算五个归一化列（供 upsert 与升级回填共用，保证字节级一致）。
pub(crate) fn normalized_columns_from_fields(
    item_type: LibraryItemType,
    title: &str,
    album_artist: Option<&str>,
    artist: Option<&str>,
    genre: Option<&str>,
) -> (String, String, String, String, String) {
    let artist_display = normalized_artist_display(item_type, album_artist, artist);
    let artist_id = subsonic_artist_id(&artist_display);
    let title_lower = title.trim().to_lowercase();
    let artist_lower = artist_display.to_lowercase();
    let genres_lower = genre.unwrap_or_default().trim().to_lowercase();
    (
        artist_display,
        artist_id,
        title_lower,
        artist_lower,
        genres_lower,
    )
}

impl NormalizedColumns {
    fn from_fields(
        item_type: LibraryItemType,
        title: &str,
        album_artist: Option<&str>,
        artist: Option<&str>,
        genre: Option<&str>,
    ) -> Self {
        let (artist_display, artist_id, title_lower, artist_lower, genres_lower) =
            normalized_columns_from_fields(item_type, title, album_artist, artist, genre);
        Self {
            artist_display,
            artist_id,
            title_lower,
            artist_lower,
            genres_lower,
        }
    }

    fn from_item(item: &LibraryItem) -> Self {
        Self::from_fields(
            item.item_type,
            &item.title,
            item.album_artist.as_deref(),
            item.artist.as_deref(),
            item.genre.as_deref(),
        )
    }
}

/// 在既有连接/事务上执行单条 upsert（与 `upsert_item` 共享完全相同的 SQL 语义）。
async fn upsert_item_on(
    conn: &mut sqlx::SqliteConnection,
    item: &LibraryItem,
    now: i64,
) -> Result<(), StorageError> {
    let streams_json = serde_json::to_string(&item.media_streams)
        .map_err(|error| StorageError::InvalidData(error.to_string()))?;
    let chapters_json = serde_json::to_string(&item.chapters)
        .map_err(|error| StorageError::InvalidData(error.to_string()))?;
    let markers_json = serde_json::to_string(&item.markers)
        .map_err(|error| StorageError::InvalidData(error.to_string()))?;
    let normalized = NormalizedColumns::from_item(item);
    sqlx::query(
            "INSERT INTO library_items (root_id, parent_id, item_type, title, sort_title, original_title, overview, year, premiere_date, season_number, episode_number, tmdb_id, douban_id, imdb_id, path, is_strm, container, file_size, file_mtime, duration_ticks, media_streams_json, chapters_json, markers_json, poster_path, backdrop_path, poster_url, backdrop_url, etag, created_at, updated_at, artist, album_artist, narrator, genre, bitrate_kbps, artist_display, artist_id, title_lower, artist_lower, genres_lower, metadata_locked, source_dev, source_ino, downloader_id, torrent_hash, missing_since) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(root_id, path) DO UPDATE SET \
             parent_id = CASE WHEN library_items.metadata_locked = 1 THEN library_items.parent_id ELSE excluded.parent_id END, \
             item_type = CASE WHEN library_items.metadata_locked = 1 THEN library_items.item_type ELSE excluded.item_type END, \
             title = CASE WHEN library_items.metadata_locked = 1 THEN library_items.title ELSE excluded.title END, \
             sort_title = CASE WHEN library_items.metadata_locked = 1 THEN library_items.sort_title ELSE excluded.sort_title END, \
             original_title = CASE WHEN library_items.metadata_locked = 1 THEN library_items.original_title ELSE excluded.original_title END, \
             overview = CASE WHEN library_items.metadata_locked = 1 THEN library_items.overview ELSE excluded.overview END, \
             year = CASE WHEN library_items.metadata_locked = 1 THEN library_items.year ELSE excluded.year END, \
             premiere_date = CASE WHEN library_items.metadata_locked = 1 THEN library_items.premiere_date ELSE excluded.premiere_date END, \
             season_number = CASE WHEN library_items.metadata_locked = 1 THEN library_items.season_number ELSE excluded.season_number END, \
             episode_number = CASE WHEN library_items.metadata_locked = 1 THEN library_items.episode_number ELSE excluded.episode_number END, \
             tmdb_id = CASE WHEN library_items.metadata_locked = 1 THEN library_items.tmdb_id ELSE excluded.tmdb_id END, \
             douban_id = CASE WHEN library_items.metadata_locked = 1 THEN library_items.douban_id ELSE excluded.douban_id END, \
             imdb_id = CASE WHEN library_items.metadata_locked = 1 THEN library_items.imdb_id ELSE excluded.imdb_id END, \
             is_strm = excluded.is_strm, \
             container = excluded.container, \
             file_size = excluded.file_size, \
             file_mtime = excluded.file_mtime, \
             duration_ticks = excluded.duration_ticks, \
             media_streams_json = excluded.media_streams_json, \
             chapters_json = excluded.chapters_json, \
             markers_json = CASE WHEN library_items.markers_locked = 1 THEN library_items.markers_json ELSE excluded.markers_json END, \
             poster_path = CASE WHEN library_items.metadata_locked = 1 THEN library_items.poster_path ELSE excluded.poster_path END, \
             backdrop_path = CASE WHEN library_items.metadata_locked = 1 THEN library_items.backdrop_path ELSE excluded.backdrop_path END, \
             poster_url = CASE WHEN library_items.metadata_locked = 1 THEN library_items.poster_url ELSE excluded.poster_url END, \
             backdrop_url = CASE WHEN library_items.metadata_locked = 1 THEN library_items.backdrop_url ELSE excluded.backdrop_url END, \
             etag = excluded.etag, \
             artist = CASE WHEN library_items.metadata_locked = 1 THEN library_items.artist ELSE excluded.artist END, \
             album_artist = CASE WHEN library_items.metadata_locked = 1 THEN library_items.album_artist ELSE excluded.album_artist END, \
             narrator = CASE WHEN library_items.metadata_locked = 1 THEN library_items.narrator ELSE excluded.narrator END, \
             genre = CASE WHEN library_items.metadata_locked = 1 THEN library_items.genre ELSE excluded.genre END, \
             bitrate_kbps = CASE WHEN library_items.metadata_locked = 1 THEN library_items.bitrate_kbps ELSE excluded.bitrate_kbps END, \
             artist_display = CASE WHEN library_items.metadata_locked = 1 THEN library_items.artist_display ELSE excluded.artist_display END, \
             artist_id = CASE WHEN library_items.metadata_locked = 1 THEN library_items.artist_id ELSE excluded.artist_id END, \
             title_lower = CASE WHEN library_items.metadata_locked = 1 THEN library_items.title_lower ELSE excluded.title_lower END, \
             artist_lower = CASE WHEN library_items.metadata_locked = 1 THEN library_items.artist_lower ELSE excluded.artist_lower END, \
             genres_lower = CASE WHEN library_items.metadata_locked = 1 THEN library_items.genres_lower ELSE excluded.genres_lower END, \
             metadata_locked = MAX(library_items.metadata_locked, excluded.metadata_locked), \
             source_dev = COALESCE(excluded.source_dev, library_items.source_dev), \
             source_ino = COALESCE(excluded.source_ino, library_items.source_ino), \
             downloader_id = COALESCE(excluded.downloader_id, library_items.downloader_id), \
             torrent_hash = COALESCE(excluded.torrent_hash, library_items.torrent_hash), \
             missing_since = excluded.missing_since, \
             updated_at = CASE WHEN \
                 library_items.parent_id IS excluded.parent_id \
                 AND (library_items.metadata_locked = 1 OR library_items.item_type = excluded.item_type) \
                 AND (library_items.metadata_locked = 1 OR library_items.title = excluded.title) \
                 AND (library_items.metadata_locked = 1 OR library_items.sort_title = excluded.sort_title) \
                 AND (library_items.metadata_locked = 1 OR library_items.original_title IS excluded.original_title) \
                 AND (library_items.metadata_locked = 1 OR library_items.overview IS excluded.overview) \
                 AND (library_items.metadata_locked = 1 OR library_items.year IS excluded.year) \
                 AND (library_items.metadata_locked = 1 OR library_items.premiere_date IS excluded.premiere_date) \
                 AND (library_items.metadata_locked = 1 OR library_items.season_number IS excluded.season_number) \
                 AND (library_items.metadata_locked = 1 OR library_items.episode_number IS excluded.episode_number) \
                 AND (library_items.metadata_locked = 1 OR library_items.tmdb_id IS excluded.tmdb_id) \
                 AND (library_items.metadata_locked = 1 OR library_items.douban_id IS excluded.douban_id) \
                 AND (library_items.metadata_locked = 1 OR library_items.imdb_id IS excluded.imdb_id) \
                 AND library_items.is_strm = excluded.is_strm \
                 AND library_items.container IS excluded.container \
                 AND library_items.file_size IS excluded.file_size \
                 AND library_items.file_mtime IS excluded.file_mtime \
                 AND library_items.duration_ticks IS excluded.duration_ticks \
                 AND library_items.media_streams_json = excluded.media_streams_json \
                 AND library_items.chapters_json = excluded.chapters_json \
                 AND (library_items.markers_locked = 1 OR library_items.markers_json = excluded.markers_json) \
                 AND (library_items.metadata_locked = 1 OR library_items.poster_path IS excluded.poster_path) \
                 AND (library_items.metadata_locked = 1 OR library_items.backdrop_path IS excluded.backdrop_path) \
                 AND (library_items.metadata_locked = 1 OR library_items.poster_url IS excluded.poster_url) \
                 AND (library_items.metadata_locked = 1 OR library_items.backdrop_url IS excluded.backdrop_url) \
                 AND library_items.etag IS excluded.etag \
                 AND (library_items.metadata_locked = 1 OR library_items.artist IS excluded.artist) \
                 AND (library_items.metadata_locked = 1 OR library_items.album_artist IS excluded.album_artist) \
                 AND (library_items.metadata_locked = 1 OR library_items.narrator IS excluded.narrator) \
                 AND (library_items.metadata_locked = 1 OR library_items.genre IS excluded.genre) \
                 AND (library_items.metadata_locked = 1 OR library_items.bitrate_kbps IS excluded.bitrate_kbps) \
                 AND (library_items.metadata_locked = 1 OR library_items.artist_display = excluded.artist_display) \
                 AND (library_items.metadata_locked = 1 OR library_items.artist_id = excluded.artist_id) \
                 AND (library_items.metadata_locked = 1 OR library_items.title_lower = excluded.title_lower) \
                 AND (library_items.metadata_locked = 1 OR library_items.artist_lower = excluded.artist_lower) \
                 AND (library_items.metadata_locked = 1 OR library_items.genres_lower = excluded.genres_lower) \
                 AND library_items.metadata_locked = MAX(library_items.metadata_locked, excluded.metadata_locked) \
                 AND library_items.source_dev IS COALESCE(excluded.source_dev, library_items.source_dev) \
                 AND library_items.source_ino IS COALESCE(excluded.source_ino, library_items.source_ino) \
                 AND library_items.downloader_id IS COALESCE(excluded.downloader_id, library_items.downloader_id) \
                 AND library_items.torrent_hash IS COALESCE(excluded.torrent_hash, library_items.torrent_hash) \
                 AND library_items.missing_since IS excluded.missing_since \
             THEN library_items.updated_at \
             ELSE MAX(excluded.updated_at, library_items.updated_at + 1) END",
        )
        .bind(item.root_id)
        .bind(item.parent_id)
        .bind(item.item_type.as_str())
        .bind(&item.title)
        .bind(&item.sort_title)
        .bind(&item.original_title)
        .bind(&item.overview)
        .bind(item.year)
        .bind(&item.premiere_date)
        .bind(item.season_number)
        .bind(item.episode_number)
        .bind(&item.tmdb_id)
        .bind(&item.douban_id)
        .bind(&item.imdb_id)
        .bind(&item.path)
        .bind(item.is_strm)
        .bind(&item.container)
        .bind(item.file_size)
        .bind(item.file_mtime)
        .bind(item.duration_ticks)
        .bind(&streams_json)
        .bind(&chapters_json)
        .bind(&markers_json)
        .bind(&item.poster_path)
        .bind(&item.backdrop_path)
        .bind(&item.poster_url)
        .bind(&item.backdrop_url)
        .bind(&item.etag)
        .bind(now)
        .bind(now)
        .bind(&item.artist)
        .bind(&item.album_artist)
        .bind(&item.narrator)
        .bind(&item.genre)
        .bind(item.bitrate_kbps)
        .bind(&normalized.artist_display)
        .bind(&normalized.artist_id)
        .bind(&normalized.title_lower)
        .bind(&normalized.artist_lower)
        .bind(&normalized.genres_lower)
        .bind(item.metadata_locked)
        .bind(item.source_dev)
        .bind(item.source_ino)
        .bind(item.downloader_id)
        .bind(&item.torrent_hash)
        .bind(item.missing_since)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

impl LibraryRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 返回底层读写连接池对（供同库其他仓储复用）。
    #[must_use]
    pub fn pools(&self) -> DbPools {
        self.pools.clone()
    }

    /// 列出全部根目录（按 ID 升序）。
    pub async fn list_roots(&self) -> Result<Vec<LibraryRoot>, StorageError> {
        let sql = format!("SELECT {ROOT_COLUMNS} FROM library_roots ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(root_from_row).collect()
    }

    /// 按 ID 查询根目录。
    pub async fn get_root(&self, id: i64) -> Result<Option<LibraryRoot>, StorageError> {
        let sql = format!("SELECT {ROOT_COLUMNS} FROM library_roots WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(root_from_row).transpose()
    }

    /// 创建根目录；路径重复返回 [`StorageError::Conflict`]。
    pub async fn create_root(&self, root: &NewLibraryRoot) -> Result<LibraryRoot, StorageError> {
        let now = unix_now();
        let hosts_json = serde_json::to_string(&root.strm_allowed_hosts)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let result = sqlx::query(
            "INSERT INTO library_roots (name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, root_dev, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(&root.name)
        .bind(root.kind.as_str())
        .bind(&root.path)
        .bind(root.strm_enabled)
        .bind(&hosts_json)
        .bind(root.enabled)
        .bind(now)
        .bind(now)
        .execute(self.pools.write())
        .await
        .map_err(|error| map_unique_conflict(error, "library root path already exists"))?;
        self.get_root(result.last_insert_rowid())
            .await?
            .ok_or_else(|| StorageError::NotFound("library root".to_owned()))
    }

    /// 部分更新根目录；不存在返回 [`StorageError::NotFound`]。
    ///
    /// 在 `BEGIN IMMEDIATE` 事务内读取当前行、校验「已有索引条目时禁止修改 kind/path」
    /// 并写回，消除 SELECT-then-UPDATE 竞态。
    pub async fn update_root(
        &self,
        id: i64,
        patch: &LibraryRootPatch,
    ) -> Result<LibraryRoot, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing_sql = format!("SELECT {ROOT_COLUMNS} FROM library_roots WHERE id = ?");
        let row = sqlx::query(&existing_sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Err(StorageError::NotFound(format!("library root {id}")));
        };
        let existing = root_from_row(&row)?;
        let name = patch.name.clone().unwrap_or(existing.name);
        let kind = patch.kind.unwrap_or(existing.kind);
        let path = patch.path.clone().unwrap_or_else(|| existing.path.clone());
        let strm_enabled = patch.strm_enabled.unwrap_or(existing.strm_enabled);
        let hosts = patch
            .strm_allowed_hosts
            .clone()
            .unwrap_or(existing.strm_allowed_hosts);
        let enabled = patch.enabled.unwrap_or(existing.enabled);
        // 与 SQL `CHECK (kind != 'audiobooks' OR strm_enabled = 0)` 保持同一不变量：
        // 有声书根目录永远不允许开启 `.strm`（.strm 仅属于 Emby 影视/音乐面）。
        if kind == LibraryRootKind::Audiobooks && strm_enabled {
            return Err(StorageError::InvalidData(
                "audiobooks roots cannot enable .strm".to_owned(),
            ));
        }
        if kind != existing.kind || path != existing.path {
            let item_count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM library_items WHERE root_id = ?")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if item_count > 0 {
                return Err(StorageError::Conflict(
                    "library root already has indexed items; delete and recreate the root or empty it first before changing kind/path".to_owned(),
                ));
            }
        }
        let hosts_json = serde_json::to_string(&hosts)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        // 修改根路径时清空挂载盘号基线，等待下一次健康扫描重新建立，避免旧盘号永久失配。
        let root_dev = if path != existing.path {
            None
        } else {
            existing.root_dev
        };
        let updated_at = unix_now().max(existing.updated_at.saturating_add(1));
        sqlx::query(
            "UPDATE library_roots SET name = ?, kind = ?, path = ?, strm_enabled = ?, strm_allowed_hosts_json = ?, enabled = ?, root_dev = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&name)
        .bind(kind.as_str())
        .bind(&path)
        .bind(strm_enabled)
        .bind(&hosts_json)
        .bind(enabled)
        .bind(root_dev)
        .bind(updated_at)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_unique_conflict(error, "library root path already exists"))?;
        let updated_sql = format!("SELECT {ROOT_COLUMNS} FROM library_roots WHERE id = ?");
        let updated = sqlx::query(&updated_sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let root = updated.as_ref().map(root_from_row).transpose()?;
        tx.commit().await?;
        root.ok_or_else(|| StorageError::NotFound(format!("library root {id}")))
    }

    /// 删除根目录（级联删除条目与播放状态）。
    pub async fn delete_root(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM library_roots WHERE id = ?")
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按 ID 查询媒体条目。
    pub async fn get_item(&self, id: i64) -> Result<Option<LibraryItem>, StorageError> {
        let sql = format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(item_from_row).transpose()
    }

    /// 按 `root_id + path` 查询媒体条目。
    pub async fn find_item_by_path(
        &self,
        root_id: i64,
        path: &str,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let sql =
            format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE root_id = ? AND path = ?");
        let row = sqlx::query(&sql)
            .bind(root_id)
            .bind(path)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(item_from_row).transpose()
    }

    /// 按 ID 查询面向播放器的可见条目（默认过滤 `missing_since IS NOT NULL` 与空壳
    /// `Series`/`Season` 容器）。
    pub async fn get_visible_item(&self, id: i64) -> Result<Option<LibraryItem>, StorageError> {
        let sql = format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ? AND missing_since IS NULL{VISIBLE_CONTAINER_FILTER}"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(item_from_row).transpose()
    }

    /// 按 ID 批量查询媒体条目（用于列表 DTO 的父级批量解析，避免 N+1）。
    ///
    /// 每批最多绑定 500 个变量，兼容仍以 999 为 `SQLITE_MAX_VARIABLE_NUMBER` 的
    /// SQLite 构建；调用方传入任意长度的 ID 列表都不会触发变量上限错误。
    pub async fn get_items_by_ids(&self, ids: &[i64]) -> Result<Vec<LibraryItem>, StorageError> {
        let mut items = Vec::new();
        for chunk in ids.chunks(500) {
            let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
                "SELECT {ITEM_COLUMNS} FROM library_items WHERE id IN ("
            ));
            for (index, id) in chunk.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                builder.push_bind(*id);
            }
            builder.push(")");
            let rows = builder.build().fetch_all(self.pools.read()).await?;
            for row in &rows {
                items.push(item_from_row(row)?);
            }
        }
        Ok(items)
    }

    /// 批量加载一组父条目的直接子条目，按 `parent_id` 分组返回（避免逐条 `parent_id = ?`
    /// 的 N+1 查询）。
    ///
    /// 每批最多绑定 500 个父 ID（`WHERE parent_id IN (...)`），任意长度的输入都不会触发
    /// SQLite 变量上限。每组子条目按 `(season_number, episode_number, id)` 升序排列，
    /// 与 Audiobookshelf 子条目顺序一致。
    pub async fn list_children_by_parent_ids(
        &self,
        parent_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<LibraryItem>>, StorageError> {
        let mut grouped: HashMap<i64, Vec<LibraryItem>> = HashMap::new();
        for chunk in parent_ids.chunks(500) {
            let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
                "SELECT {ITEM_COLUMNS} FROM library_items WHERE parent_id IN ("
            ));
            for (index, parent_id) in chunk.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                builder.push_bind(*parent_id);
            }
            builder.push(
                ") ORDER BY parent_id ASC, COALESCE(season_number, 0) ASC, COALESCE(episode_number, 0) ASC, id ASC",
            );
            let rows = builder.build().fetch_all(self.pools.read()).await?;
            for row in &rows {
                let item = item_from_row(row)?;
                if let Some(parent_id) = item.parent_id {
                    grouped.entry(parent_id).or_default().push(item);
                }
            }
        }
        Ok(grouped)
    }

    /// 按 `root_id + path` 原子新增或更新条目；内容未变化时不推进 `updated_at`。
    ///
    /// 使用单条 `INSERT ... ON CONFLICT(root_id, path) DO UPDATE`，并发扫描/写入不会
    /// 产生先查后写的竞态。`markers_locked = 1` 的条目保留管理员标记，扫描器草稿中的
    /// `markers` 永不覆盖它。
    /// 按 `root_id + path` 原子新增或更新条目；内容未变化时不推进 `updated_at`。
    ///
    /// 使用单条 `INSERT ... ON CONFLICT(root_id, path) DO UPDATE`，并发扫描/写入不会
    /// 产生先查后写的竞态。`markers_locked = 1` 的条目保留管理员标记，扫描器草稿中的
    /// `markers` 永不覆盖它。
    pub async fn upsert_item(&self, draft: &NewLibraryItem) -> Result<LibraryItem, StorageError> {
        let now = unix_now();
        let item = draft.to_item(0, now, now);
        let mut conn = self.pools.write().acquire().await?;
        upsert_item_on(&mut conn, &item, now).await?;
        drop(conn);
        self.find_item_by_path(draft.root_id, &draft.path)
            .await?
            .ok_or_else(|| StorageError::NotFound("library item".to_owned()))
    }

    /// 批量原子新增或更新条目：每 250 条一个 `BEGIN IMMEDIATE` 事务，按输入顺序返回。
    ///
    /// 每个事务内逐条复用 [`upsert_item`] 的冲突更新语义（含 `markers_locked` 保护与
    /// 内容未变化时不推进 `updated_at`），提交前在事务内回读全部行。
    pub async fn upsert_items_batch(
        &self,
        drafts: &[NewLibraryItem],
    ) -> Result<Vec<LibraryItem>, StorageError> {
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        let now = unix_now();
        let mut output = Vec::with_capacity(drafts.len());
        for chunk in drafts.chunks(LIBRARY_UPSERT_BATCH_SIZE) {
            let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
            for draft in chunk {
                let item = draft.to_item(0, now, now);
                upsert_item_on(&mut tx, &item, now).await?;
            }
            let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
                "SELECT {ITEM_COLUMNS} FROM library_items WHERE (root_id, path) IN ("
            ));
            for (index, draft) in chunk.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                builder
                    .push("(")
                    .push_bind(draft.root_id)
                    .push(", ")
                    .push_bind(&draft.path)
                    .push(")");
            }
            builder.push(")");
            let rows = builder.build().fetch_all(&mut *tx).await?;
            let mut by_key: HashMap<(i64, String), LibraryItem> =
                HashMap::with_capacity(rows.len());
            for row in &rows {
                let item = item_from_row(row)?;
                by_key.insert((item.root_id, item.path.clone()), item);
            }
            // 在提交前按输入顺序回填结果：同一 chunk 内重复的 (root_id, path) 必须都能
            // 取到最终行，且 commit 之后不可能再出现 NotFound。
            let mut chunk_output = Vec::with_capacity(chunk.len());
            for draft in chunk {
                let item = by_key
                    .get(&(draft.root_id, draft.path.clone()))
                    .cloned()
                    .ok_or_else(|| StorageError::NotFound("library item".to_owned()))?;
                chunk_output.push(item);
            }
            tx.commit().await?;
            output.extend(chunk_output);
        }
        Ok(output)
    }

    /// 按 ID 删除媒体条目（级联删除子条目与播放状态）。
    pub async fn delete_item(&self, id: i64) -> Result<bool, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query("DELETE FROM library_items WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按 `root_id + path` 删除媒体条目。
    pub async fn delete_item_by_path(
        &self,
        root_id: i64,
        path: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query("DELETE FROM library_items WHERE root_id = ? AND path = ?")
            .bind(root_id)
            .bind(path)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 将仍活跃的视频条目原子标记为失联（保留行、播放进度、托管封面与字幕）。
    pub async fn mark_items_missing(
        &self,
        root_id: i64,
        ids: &[i64],
        now: i64,
    ) -> Result<u64, StorageError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let mut updated = 0_u64;
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "UPDATE library_items SET missing_since = COALESCE(missing_since, ?), updated_at = MAX(?, updated_at + 1) WHERE root_id = ? AND missing_since IS NULL AND item_type IN ('Movie', 'Episode') AND id IN ({placeholders})"
            );
            let mut query = sqlx::query(&sql).bind(now).bind(now).bind(root_id);
            for id in chunk {
                query = query.bind(*id);
            }
            let result = query.execute(&mut *tx).await?;
            updated = updated.saturating_add(result.rows_affected());
        }
        tx.commit().await?;
        Ok(updated)
    }

    /// 列出全部失联条目（按根目录、条目 ID 升序），仅供孤儿巡检与显式清理使用。
    pub async fn list_missing_items(&self) -> Result<Vec<LibraryItem>, StorageError> {
        let sql = format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE missing_since IS NOT NULL ORDER BY root_id ASC, id ASC"
        );
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(item_from_row).collect()
    }

    /// 仅删除仍处于失联状态的叶子条目；活跃条目或仍有子条目的条目返回 false。
    pub async fn delete_item_if_missing(&self, id: i64) -> Result<bool, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "DELETE FROM library_items WHERE id = ? AND missing_since IS NOT NULL AND NOT EXISTS (SELECT 1 FROM library_items AS child WHERE child.parent_id = library_items.id)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 原子删除一组失联条目；任意一条不满足「存在、失联、无子条目」即整体回滚。
    pub async fn delete_missing_items(&self, ids: &[i64]) -> Result<bool, StorageError> {
        if ids.is_empty() {
            return Ok(true);
        }
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        for id in ids {
            let result = sqlx::query(
                "DELETE FROM library_items WHERE id = ? AND missing_since IS NOT NULL AND NOT EXISTS (SELECT 1 FROM library_items AS child WHERE child.parent_id = library_items.id)",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() != 1 {
                tx.rollback().await?;
                return Ok(false);
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// 原子删除一组条目（显式安全删除使用；删除前调用方已完成全部护栏校验）。
    pub async fn delete_items(&self, ids: &[i64]) -> Result<Vec<i64>, StorageError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let mut deleted = Vec::new();
        for chunk in ids.chunks(500) {
            let mut builder =
                QueryBuilder::<sqlx::Sqlite>::new("DELETE FROM library_items WHERE id IN (");
            for (index, id) in chunk.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                builder.push_bind(*id);
            }
            builder.push(") RETURNING id");
            let rows: Vec<i64> = builder.build_query_scalar().fetch_all(&mut *tx).await?;
            deleted.extend(rows);
        }
        tx.commit().await?;
        deleted.sort_unstable();
        deleted.dedup();
        Ok(deleted)
    }

    /// 原子写入条目的下载器/种子绑定。
    pub async fn set_item_torrent_binding(
        &self,
        item_id: i64,
        root_id: i64,
        downloader_id: i64,
        torrent_hash: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE library_items SET downloader_id = ?, torrent_hash = ?, updated_at = MAX(?, updated_at + 1) WHERE id = ? AND root_id = ? AND missing_since IS NULL",
        )
        .bind(downloader_id)
        .bind(torrent_hash)
        .bind(unix_now())
        .bind(item_id)
        .bind(root_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 仅当绑定仍匹配时原子清除（避免竞态覆盖新绑定）。
    pub async fn clear_item_torrent_binding(
        &self,
        item_id: i64,
        downloader_id: i64,
        torrent_hash: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "UPDATE library_items SET downloader_id = NULL, torrent_hash = NULL, updated_at = MAX(?, updated_at + 1) WHERE id = ? AND downloader_id = ? AND torrent_hash = ?",
        )
        .bind(unix_now())
        .bind(item_id)
        .bind(downloader_id)
        .bind(torrent_hash)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按 `(root_id, source_dev, source_ino)` 查找条目（同盘挪动无损继承）。
    pub async fn find_item_by_inode(
        &self,
        root_id: i64,
        dev: i64,
        ino: i64,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let sql = format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE root_id = ? AND source_dev = ? AND source_ino = ? ORDER BY id ASC LIMIT 1"
        );
        let row = sqlx::query(&sql)
            .bind(root_id)
            .bind(dev)
            .bind(ino)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(item_from_row).transpose()
    }

    /// 同盘挪动：调用方显式选定旧条目 `item_id` 与旧路径 `old_path`，按
    /// `(id, root_id, source_dev, source_ino, old_path)` 精确原地更新 `path`，完整保留
    /// 条目 ID、锁定标记、播放进度、托管封面与字幕。
    ///
    /// 绝不按 inode 盲选低 ID 行：同 inode 可能存在多个活跃硬链接，调用方必须自行
    /// 排除共享 inode 的歧义并传入确切的旧条目。新路径已被其他条目占用时返回
    /// [`StorageError::Conflict`]，绝不覆盖已有条目。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_item_path_for_inode(
        &self,
        item_id: i64,
        root_id: i64,
        dev: i64,
        ino: i64,
        old_path: &str,
        new_path: &str,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let select_sql = format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ? AND root_id = ? AND source_dev = ? AND source_ino = ? AND path = ?"
        );
        let row = sqlx::query(&select_sql)
            .bind(item_id)
            .bind(root_id)
            .bind(dev)
            .bind(ino)
            .bind(old_path)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let existing = item_from_row(&row)?;
        if existing.id != item_id || existing.path != old_path {
            return Err(StorageError::InvalidData(
                "inode path update selected an unexpected library item".to_owned(),
            ));
        }
        if existing.path == new_path {
            tx.commit().await?;
            return Ok(Some(existing));
        }
        let conflict: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM library_items WHERE root_id = ? AND path = ? AND id <> ? LIMIT 1",
        )
        .bind(root_id)
        .bind(new_path)
        .bind(existing.id)
        .fetch_optional(&mut *tx)
        .await?;
        if conflict.is_some() {
            return Err(StorageError::Conflict(format!(
                "library item path already exists: {new_path}"
            )));
        }
        let now = unix_now();
        sqlx::query(
            "UPDATE library_items SET path = ?, missing_since = NULL, updated_at = MAX(?, updated_at + 1) WHERE id = ? AND root_id = ? AND source_dev = ? AND source_ino = ? AND path = ?",
        )
        .bind(new_path)
        .bind(now)
        .bind(item_id)
        .bind(root_id)
        .bind(dev)
        .bind(ino)
        .bind(old_path)
        .execute(&mut *tx)
        .await?;
        let updated_sql = format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ?");
        let updated = sqlx::query(&updated_sql)
            .bind(item_id)
            .fetch_optional(&mut *tx)
            .await?;
        let item = updated.as_ref().map(item_from_row).transpose()?;
        tx.commit().await?;
        Ok(item)
    }

    /// 仅更新条目封面路径（供扫描器在 `metadata_locked` 下刷新源目录本地封面）。
    ///
    /// 托管封面由锁定保护，绝不通过该入口写入；调用方必须已确认路径来自库根内
    /// 本地发现。不修改任何文本/层级/锁定字段。
    pub async fn update_item_artwork_paths(
        &self,
        item_id: i64,
        poster_path: Option<&str>,
        backdrop_path: Option<&str>,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let now = unix_now();
        let result = sqlx::query(
            "UPDATE library_items SET poster_path = ?, backdrop_path = ?, updated_at = MAX(?, updated_at + 1) WHERE id = ?",
        )
        .bind(poster_path)
        .bind(backdrop_path)
        .bind(now)
        .bind(item_id)
        .execute(self.pools.write())
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_item(item_id).await
    }

    /// 手动识别/托管刮削写入元数据并设置（或解除）`metadata_locked`。
    ///
    /// 该方法是唯一允许解除 `metadata_locked` 的写入口；普通扫描 upsert 永不降锁。
    pub async fn update_identity_locked(
        &self,
        item_id: i64,
        update: &LibraryIdentityUpdate,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let existing_sql = format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ?");
        let row = sqlx::query(&existing_sql)
            .bind(item_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let existing = item_from_row(&row)?;
        let normalized =
            NormalizedColumns::from_fields(update.item_type, &update.title, None, None, None);
        let now = unix_now();
        sqlx::query(
            "UPDATE library_items SET parent_id = ?, item_type = ?, title = ?, sort_title = ?, original_title = ?, overview = ?, year = ?, premiere_date = ?, season_number = ?, episode_number = ?, tmdb_id = ?, imdb_id = ?, poster_path = ?, backdrop_path = ?, poster_url = ?, backdrop_url = ?, metadata_locked = ?, artist_display = ?, artist_id = ?, title_lower = ?, artist_lower = ?, genres_lower = ?, updated_at = MAX(?, updated_at + 1) WHERE id = ?",
        )
        .bind(update.parent_id)
        .bind(update.item_type.as_str())
        .bind(&update.title)
        .bind(&update.sort_title)
        .bind(&update.original_title)
        .bind(&update.overview)
        .bind(update.year)
        .bind(&update.premiere_date)
        .bind(update.season_number)
        .bind(update.episode_number)
        .bind(&update.tmdb_id)
        .bind(&update.imdb_id)
        .bind(&update.poster_path)
        .bind(&update.backdrop_path)
        .bind(&update.poster_url)
        .bind(&update.backdrop_url)
        .bind(update.metadata_locked)
        .bind(&normalized.artist_display)
        .bind(&normalized.artist_id)
        .bind(&normalized.title_lower)
        .bind(&normalized.artist_lower)
        .bind(&normalized.genres_lower)
        .bind(now)
        .bind(existing.id)
        .execute(&mut *tx)
        .await?;
        let updated_sql = format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ?");
        let updated = sqlx::query(&updated_sql)
            .bind(existing.id)
            .fetch_optional(&mut *tx)
            .await?;
        let item = updated.as_ref().map(item_from_row).transpose()?;
        tx.commit().await?;
        Ok(item)
    }

    /// 记录根目录挂载设备号（Unix `st_dev`）；不推进 `updated_at`。
    pub async fn set_root_dev(
        &self,
        root_id: i64,
        root_dev: Option<i64>,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query("UPDATE library_roots SET root_dev = ? WHERE id = ?")
            .bind(root_dev)
            .bind(root_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// 仅当条目没有子条目时删除（用于清理孤儿虚拟父节点，绝不级联误删子条目）。
    pub async fn delete_item_if_childless(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query(
            "DELETE FROM library_items WHERE id = ? AND NOT EXISTS (SELECT 1 FROM library_items AS child WHERE child.parent_id = library_items.id)",
        )
        .bind(id)
        .execute(self.pools.write())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按过滤器查询条目（排序稳定，带 `id` 次序键）。
    ///
    /// `recursive` + `parent_id` 通过递归 CTE 子查询筛选后代，只绑定一个 `parent_id`
    /// 变量，不再物化后代 ID 列表，因此剧集数量再多也不会触碰 SQLite 变量上限。
    pub async fn list_items(
        &self,
        filter: &LibraryItemFilter,
    ) -> Result<Vec<LibraryItem>, StorageError> {
        let recursive_parent = if filter.recursive {
            filter.parent_id
        } else {
            None
        };
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(String::new());
        push_recursive_prefix(&mut builder, recursive_parent);
        builder.push(format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE 1 = 1"
        ));
        push_conditions(&mut builder, filter, recursive_parent);
        let order_column = match filter.sort_by {
            LibrarySort::SortName => "sort_title COLLATE NOCASE",
            LibrarySort::ProductionYear => "COALESCE(year, 0)",
            LibrarySort::PremiereDate => "COALESCE(premiere_date, '')",
            LibrarySort::DateCreated => "created_at",
            LibrarySort::DateUpdated => "updated_at",
            LibrarySort::IndexNumber => "COALESCE(episode_number, 0)",
        };
        let direction = if filter.descending { "DESC" } else { "ASC" };
        builder.push(format!(" ORDER BY {order_column} {direction}, id ASC"));
        if let Some(limit) = filter.limit {
            builder
                .push(" LIMIT ")
                .push_bind(i64::try_from(limit).unwrap_or(i64::MAX));
            if filter.offset > 0 {
                builder
                    .push(" OFFSET ")
                    .push_bind(i64::try_from(filter.offset).unwrap_or(i64::MAX));
            }
        } else if filter.offset > 0 {
            builder
                .push(" LIMIT -1 OFFSET ")
                .push_bind(i64::try_from(filter.offset).unwrap_or(i64::MAX));
        }
        let rows = builder.build().fetch_all(self.pools.read()).await?;
        rows.iter().map(item_from_row).collect()
    }

    /// 统计满足过滤器的条目总数。
    pub async fn count_items(&self, filter: &LibraryItemFilter) -> Result<u64, StorageError> {
        let recursive_parent = if filter.recursive {
            filter.parent_id
        } else {
            None
        };
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(String::new());
        push_recursive_prefix(&mut builder, recursive_parent);
        builder.push("SELECT COUNT(*) FROM library_items WHERE 1 = 1");
        push_conditions(&mut builder, filter, recursive_parent);
        let count: i64 = builder
            .build_query_scalar()
            .fetch_one(self.pools.read())
            .await?;
        u64::try_from(count).map_err(|_| StorageError::InvalidData("negative count".to_owned()))
    }

    /// 更新条目的标准标记槽位并锁定标记（后续扫描不再覆盖）；条目不存在返回 `None`。
    ///
    /// 读取当前行、计算单调递增的 `updated_at`、写回与回读都在写池的
    /// `BEGIN IMMEDIATE` 事务内完成，并发更新不会让 `updated_at` 回退或丢失。
    pub async fn update_markers(
        &self,
        item_id: i64,
        markers: &Markers,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let sql = format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ?");
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query(&sql)
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let existing = item_from_row(&row)?;
        let updated_at = unix_now().max(existing.updated_at.saturating_add(1));
        let markers_json = serde_json::to_string(markers)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        sqlx::query(
            "UPDATE library_items SET markers_json = ?, markers_locked = 1, updated_at = ? WHERE id = ?",
        )
        .bind(markers_json)
        .bind(updated_at)
        .bind(item_id)
        .execute(&mut *transaction)
        .await?;
        let row = sqlx::query(&sql)
            .bind(item_id)
            .fetch_one(&mut *transaction)
            .await?;
        let updated = item_from_row(&row)?;
        transaction.commit().await?;
        Ok(Some(updated))
    }

    /// 按类型统计条目数量；`root_ids` 为 `None` 时统计全部。
    pub async fn item_counts(
        &self,
        root_ids: Option<&[i64]>,
    ) -> Result<LibraryCounts, StorageError> {
        let mut counts = LibraryCounts::default();
        let rows: Vec<(String, i64)> = match root_ids {
            Some([]) => return Ok(counts),
            Some(ids) => {
                let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
                    "SELECT item_type, COUNT(*) FROM library_items WHERE missing_since IS NULL{VISIBLE_CONTAINER_FILTER} AND root_id IN ("
                ));
                for (index, id) in ids.iter().enumerate() {
                    if index > 0 {
                        builder.push(", ");
                    }
                    builder.push_bind(*id);
                }
                builder.push(") GROUP BY item_type");
                builder
                    .build_query_as()
                    .fetch_all(self.pools.read())
                    .await?
            }
            None => {
                let sql = format!(
                    "SELECT item_type, COUNT(*) FROM library_items WHERE missing_since IS NULL{VISIBLE_CONTAINER_FILTER} GROUP BY item_type"
                );
                sqlx::query_as(&sql).fetch_all(self.pools.read()).await?
            }
        };
        for (item_type, count) in rows {
            let count = u64::try_from(count).unwrap_or(0);
            counts.total = counts.total.saturating_add(count);
            match item_type.as_str() {
                "Movie" => counts.movies = count,
                "Series" => counts.series = count,
                "Season" => counts.seasons = count,
                "Episode" => counts.episodes = count,
                "MusicAlbum" => counts.music_albums = count,
                "Audio" => counts.audio = count,
                "Audiobook" => counts.audiobooks = count,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// 列出启用 Music 根目录内的艺术家聚合（按 Unicode 小写名称升序，不加载歌曲）。
    ///
    /// 直接使用 Rust 写入的 `artist_id` / `artist_display` / `artist_lower` 归一化列，
    /// 不再在 SQL 里用只支持 ASCII 的 `LOWER()` 或 `SELECT DISTINCT` 扫描整张表。
    pub async fn list_music_artists(
        &self,
        root_ids: &[i64],
    ) -> Result<Vec<MusicArtistSummary>, StorageError> {
        if root_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
            "WITH ranked AS (SELECT artist_display, artist_lower, id, \
             ROW_NUMBER() OVER (PARTITION BY artist_id ORDER BY sort_title COLLATE NOCASE ASC, id ASC) AS rn, \
             COUNT(*) OVER (PARTITION BY artist_id) AS album_count \
             FROM library_items WHERE item_type = 'MusicAlbum' AND ",
        );
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(
            ") SELECT artist_display, album_count, id FROM ranked WHERE rn = 1 \
             ORDER BY artist_lower ASC, artist_display ASC",
        );
        let rows: Vec<(String, i64, i64)> = builder
            .build_query_as()
            .fetch_all(self.pools.read())
            .await?;
        Ok(rows
            .into_iter()
            .map(|(name, album_count, cover_album_id)| MusicArtistSummary {
                name,
                album_count,
                cover_album_id: Some(cover_album_id),
            })
            .collect())
    }

    /// 按索引化的 `artist_id` 查询单个艺术家的全部专辑（已按排序键升序）。
    ///
    /// 使用 `(root_id, item_type, artist_id, sort_title COLLATE NOCASE, id)` 复合索引，
    /// 不加载歌曲聚合、也不做全目录 `SELECT DISTINCT`。
    pub async fn music_artist_albums_by_id(
        &self,
        root_ids: &[i64],
        artist_id: &str,
    ) -> Result<Vec<LibraryItem>, StorageError> {
        if root_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE item_type = 'MusicAlbum' AND "
        ));
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(" AND artist_id = ").push_bind(artist_id);
        builder.push(" ORDER BY sort_title COLLATE NOCASE ASC, id ASC");
        let rows = builder.build().fetch_all(self.pools.read()).await?;
        rows.iter().map(item_from_row).collect()
    }

    /// `getArtist` 用：按 `artist_id` 查询展示名与专辑聚合；无匹配返回 `None`。
    pub async fn list_music_artist_albums_by_id(
        &self,
        root_ids: &[i64],
        artist_id: &str,
    ) -> Result<Option<(String, Vec<MusicAlbumStats>)>, StorageError> {
        if root_ids.is_empty() {
            return Ok(None);
        }
        let albums = self.music_artist_albums_by_id(root_ids, artist_id).await?;
        if albums.is_empty() {
            return Ok(None);
        }
        let mut name_builder = QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT artist_display FROM library_items WHERE item_type = 'MusicAlbum' AND ",
        );
        push_root_filter(&mut name_builder, "root_id", root_ids);
        name_builder
            .push(" AND artist_id = ")
            .push_bind(artist_id)
            .push(" LIMIT 1");
        let Some(name) = name_builder
            .build_query_scalar::<String>()
            .fetch_optional(self.pools.read())
            .await?
        else {
            return Ok(None);
        };
        let stats = self.music_album_stats_for_items(root_ids, albums).await?;
        Ok(Some((name, stats)))
    }

    /// 专辑的第一首歌曲（`(season_number, episode_number, title, id)` 升序 `LIMIT 1`）。
    pub async fn first_music_album_song(
        &self,
        root_ids: &[i64],
        album_id: i64,
    ) -> Result<Option<LibraryItem>, StorageError> {
        if root_ids.is_empty() {
            return Ok(None);
        }
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE item_type = 'Audio' AND parent_id = "
        ));
        builder.push_bind(album_id);
        builder.push(" AND ");
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(
            " ORDER BY COALESCE(season_number, 0) ASC, COALESCE(episode_number, 0) ASC, \
             title_lower ASC, title ASC, id ASC LIMIT 1",
        );
        let row = builder.build().fetch_optional(self.pools.read()).await?;
        row.as_ref().map(item_from_row).transpose()
    }

    /// 批量查询多张专辑的第一首歌曲（`ROW_NUMBER()` 按
    /// `(COALESCE(season_number, 0), COALESCE(episode_number, 0), sort_title COLLATE NOCASE, id)`
    /// 升序取 `rn = 1`），按专辑 ID 每批 400 个分块查询，返回 `parent_id -> 第一首歌`。
    pub async fn first_music_songs_for_albums(
        &self,
        root_ids: &[i64],
        album_ids: &[i64],
    ) -> Result<HashMap<i64, LibraryItem>, StorageError> {
        const ALBUM_ID_CHUNK: usize = 400;
        if root_ids.is_empty() || album_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut songs = HashMap::new();
        for chunk in album_ids.chunks(ALBUM_ID_CHUNK) {
            let mut builder = QueryBuilder::<sqlx::Sqlite>::new("WITH ranked AS (SELECT ");
            builder.push(ITEM_COLUMNS);
            builder.push(
                ", ROW_NUMBER() OVER (PARTITION BY parent_id ORDER BY \
                 COALESCE(season_number, 0) ASC, COALESCE(episode_number, 0) ASC, \
                 sort_title COLLATE NOCASE ASC, id ASC) AS rn \
                 FROM library_items WHERE item_type = 'Audio' AND parent_id IN (",
            );
            push_int_list(&mut builder, chunk);
            builder.push(") AND ");
            push_root_filter(&mut builder, "root_id", root_ids);
            builder.push(") SELECT ");
            builder.push(ITEM_COLUMNS);
            builder.push(" FROM ranked WHERE rn = 1");
            let rows = builder.build().fetch_all(self.pools.read()).await?;
            for row in &rows {
                let item = item_from_row(row)?;
                if let Some(parent_id) = item.parent_id {
                    songs.insert(parent_id, item);
                }
            }
        }
        Ok(songs)
    }

    /// SQL 排序 + 过滤 + `LIMIT`/`OFFSET` 的专辑列表（启用 Music 根目录内）。
    pub async fn list_music_album_list(
        &self,
        query: &MusicAlbumListQuery<'_>,
    ) -> Result<Vec<MusicAlbumStats>, StorageError> {
        if query.root_ids.is_empty() || query.limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(query.limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(query.offset).unwrap_or(i64::MAX);
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new("");
        match query.kind {
            MusicAlbumListKind::Recent { user_id } => {
                builder.push(
                    "WITH recent AS (SELECT ps.item_id, ROW_NUMBER() OVER (ORDER BY ps.last_played_at DESC, ps.item_id ASC) AS play_order \
                     FROM user_play_states ps WHERE ps.user_id = ",
                );
                builder.push_bind(user_id);
                builder.push(
                    " AND ps.last_played_at IS NOT NULL \
                     ORDER BY ps.last_played_at DESC, ps.item_id ASC LIMIT 1000), \
                     resolved AS (SELECT CASE WHEN it.item_type = 'MusicAlbum' THEN it.id \
                     WHEN it.item_type = 'Audio' AND p.item_type = 'MusicAlbum' THEN p.id END AS album_id, r.play_order \
                     FROM recent r JOIN library_items it ON it.id = r.item_id LEFT JOIN library_items p ON p.id = it.parent_id \
                     WHERE it.root_id IN (",
                );
                push_int_list(&mut builder, query.root_ids);
                builder.push(
                    ") AND (it.item_type = 'MusicAlbum' OR (it.item_type = 'Audio' AND p.item_type = 'MusicAlbum' AND p.root_id IN (",
                );
                push_int_list(&mut builder, query.root_ids);
                builder.push(
                    ")))), dedup AS (SELECT album_id, MIN(play_order) AS first_order FROM resolved WHERE album_id IS NOT NULL GROUP BY album_id) ",
                );
                builder.push(format!(
                    "SELECT {ITEM_COLUMNS} FROM library_items JOIN dedup ON dedup.album_id = library_items.id \
                     WHERE item_type = 'MusicAlbum' AND "
                ));
                push_root_filter(&mut builder, "root_id", query.root_ids);
                push_album_filters(&mut builder, query);
                builder.push(" ORDER BY dedup.first_order ASC, library_items.id ASC LIMIT ");
                builder.push_bind(limit);
                builder.push(" OFFSET ");
                builder.push_bind(offset);
            }
            MusicAlbumListKind::Starred { user_id } => {
                builder.push(
                    "WITH starred AS (SELECT s.item_id, ROW_NUMBER() OVER (ORDER BY s.starred_at DESC, s.item_id ASC) AS star_order \
                     FROM subsonic_stars s WHERE s.user_id = ",
                );
                builder.push_bind(user_id);
                builder.push(
                    "), \
                     resolved AS (SELECT CASE WHEN it.item_type = 'MusicAlbum' THEN it.id \
                     WHEN it.item_type = 'Audio' AND p.item_type = 'MusicAlbum' THEN p.id END AS album_id, st.star_order \
                     FROM starred st JOIN library_items it ON it.id = st.item_id LEFT JOIN library_items p ON p.id = it.parent_id \
                     WHERE it.root_id IN (",
                );
                push_int_list(&mut builder, query.root_ids);
                builder.push(
                    ") AND (it.item_type = 'MusicAlbum' OR (it.item_type = 'Audio' AND p.item_type = 'MusicAlbum' AND p.root_id IN (",
                );
                push_int_list(&mut builder, query.root_ids);
                builder.push(
                    ")))), dedup AS (SELECT album_id, MIN(star_order) AS first_order FROM resolved WHERE album_id IS NOT NULL GROUP BY album_id) ",
                );
                builder.push(format!(
                    "SELECT {ITEM_COLUMNS} FROM library_items JOIN dedup ON dedup.album_id = library_items.id \
                     WHERE item_type = 'MusicAlbum' AND "
                ));
                push_root_filter(&mut builder, "root_id", query.root_ids);
                push_album_filters(&mut builder, query);
                builder.push(" ORDER BY dedup.first_order ASC, library_items.id ASC LIMIT ");
                builder.push_bind(limit);
                builder.push(" OFFSET ");
                builder.push_bind(offset);
            }
            other => {
                builder.push(format!(
                    "SELECT {ITEM_COLUMNS} FROM library_items WHERE item_type = 'MusicAlbum' AND "
                ));
                push_root_filter(&mut builder, "root_id", query.root_ids);
                push_album_filters(&mut builder, query);
                match other {
                    MusicAlbumListKind::Newest => {
                        builder.push(" ORDER BY created_at DESC, id DESC");
                    }
                    MusicAlbumListKind::AlphabeticalByName => {
                        builder.push(" ORDER BY sort_title COLLATE NOCASE ASC, id ASC");
                    }
                    MusicAlbumListKind::AlphabeticalByArtist => {
                        builder.push(
                            " ORDER BY artist_lower ASC, artist_display ASC, \
                             sort_title COLLATE NOCASE ASC, id ASC",
                        );
                    }
                    MusicAlbumListKind::Random => {
                        builder.push(" ORDER BY RANDOM()");
                    }
                    MusicAlbumListKind::Recent { .. } | MusicAlbumListKind::Starred { .. } => {}
                }
                builder.push(" LIMIT ");
                builder.push_bind(limit);
                builder.push(" OFFSET ");
                builder.push_bind(offset);
            }
        }
        let rows = builder.build().fetch_all(self.pools.read()).await?;
        let albums = rows
            .iter()
            .map(item_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        self.music_album_stats_for_items(query.root_ids, albums)
            .await
    }

    /// 按 ID 集合查询启用 Music 根目录内专辑的歌曲聚合。
    pub async fn music_album_stats_for_ids(
        &self,
        root_ids: &[i64],
        album_ids: &[i64],
    ) -> Result<Vec<MusicAlbumStats>, StorageError> {
        if root_ids.is_empty() || album_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE item_type = 'MusicAlbum' AND "
        ));
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(" AND id IN (");
        push_int_list(&mut builder, album_ids);
        builder.push(")");
        let rows = builder.build().fetch_all(self.pools.read()).await?;
        let albums = rows
            .iter()
            .map(item_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        self.music_album_stats_for_items(root_ids, albums).await
    }

    /// SQL 有界艺术家搜索（`LIKE ... ESCAPE '\'` + `LIMIT`/`OFFSET`）。
    pub async fn search_music_artists(
        &self,
        root_ids: &[i64],
        needle_lowercase: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<MusicArtistSummary>, StorageError> {
        if root_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let pattern = music_like_pattern(needle_lowercase);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
            "WITH matched AS (SELECT artist_display, artist_lower, id, \
             ROW_NUMBER() OVER (PARTITION BY artist_id ORDER BY sort_title COLLATE NOCASE ASC, id ASC) AS rn, \
             COUNT(*) OVER (PARTITION BY artist_id) AS album_count \
             FROM library_items WHERE item_type = 'MusicAlbum' AND ",
        );
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(" AND artist_lower LIKE ");
        builder.push_bind(&pattern);
        builder.push(
            " ESCAPE '\\') \
             SELECT artist_display, album_count, id FROM matched WHERE rn = 1 \
             ORDER BY artist_lower ASC, artist_display ASC LIMIT ",
        );
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);
        let rows: Vec<(String, i64, i64)> = builder
            .build_query_as()
            .fetch_all(self.pools.read())
            .await?;
        Ok(rows
            .into_iter()
            .map(|(name, album_count, cover_album_id)| MusicArtistSummary {
                name,
                album_count,
                cover_album_id: Some(cover_album_id),
            })
            .collect())
    }

    /// SQL 有界专辑搜索（标题 / 展示艺术家 / `artist`，大小写不敏感）。
    pub async fn search_music_albums(
        &self,
        root_ids: &[i64],
        needle_lowercase: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<MusicAlbumStats>, StorageError> {
        if root_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let pattern = music_like_pattern(needle_lowercase);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {ITEM_COLUMNS} FROM library_items WHERE item_type = 'MusicAlbum' AND "
        ));
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(" AND (title_lower LIKE ");
        builder.push_bind(&pattern);
        builder.push(" ESCAPE '\\' OR artist_lower LIKE ");
        builder.push_bind(&pattern);
        builder.push(" ESCAPE '\\' OR COALESCE(artist, '') LIKE ");
        builder.push_bind(&pattern);
        builder.push(
            " ESCAPE '\\') \
             ORDER BY sort_title COLLATE NOCASE ASC, id ASC LIMIT ",
        );
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);
        let rows = builder.build().fetch_all(self.pools.read()).await?;
        let albums = rows
            .iter()
            .map(item_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        self.music_album_stats_for_items(root_ids, albums).await
    }

    /// SQL 有界歌曲搜索（歌曲标题 / 专辑标题 / 歌曲艺术家 / 专辑展示艺术家）。
    pub async fn search_music_songs(
        &self,
        root_ids: &[i64],
        needle_lowercase: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<MusicSongEntry>, StorageError> {
        if root_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let pattern = music_like_pattern(needle_lowercase);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {ITEM_COLUMNS_S} FROM library_items s \
             LEFT JOIN library_items a ON a.id = s.parent_id AND a.item_type = 'MusicAlbum' AND a.root_id IN ("
        ));
        push_int_list(&mut builder, root_ids);
        builder.push(") WHERE s.item_type = 'Audio' AND s.root_id IN (");
        push_int_list(&mut builder, root_ids);
        builder.push(") AND (s.title_lower LIKE ");
        builder.push_bind(&pattern);
        builder.push(" ESCAPE '\\' OR COALESCE(a.title_lower, '') LIKE ");
        builder.push_bind(&pattern);
        builder.push(" ESCAPE '\\' OR s.artist_lower LIKE ");
        builder.push_bind(&pattern);
        builder.push(" ESCAPE '\\' OR COALESCE(a.artist_lower, '') LIKE ");
        builder.push_bind(&pattern);
        builder.push(" ESCAPE '\\' OR COALESCE(s.artist, '') LIKE ");
        builder.push_bind(&pattern);
        builder.push(
            " ESCAPE '\\') \
             ORDER BY s.title_lower ASC, s.title ASC, s.id ASC LIMIT ",
        );
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);
        let rows = builder.build().fetch_all(self.pools.read()).await?;
        let songs = rows
            .iter()
            .map(item_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let parent_ids: Vec<i64> = songs
            .iter()
            .filter_map(|song| song.parent_id)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let albums = self.get_items_by_ids(&parent_ids).await?;
        let album_by_id: HashMap<i64, LibraryItem> = albums
            .into_iter()
            .filter(|album| {
                album.item_type == LibraryItemType::MusicAlbum && root_ids.contains(&album.root_id)
            })
            .map(|album| (album.id, album))
            .collect();
        Ok(songs
            .into_iter()
            .map(|song| {
                let album = song
                    .parent_id
                    .and_then(|parent_id| album_by_id.get(&parent_id).cloned());
                MusicSongEntry { song, album }
            })
            .collect())
    }

    /// 为已加载的专辑补齐歌曲数量/时长聚合（一次 SQL，仅限启用 Music 根目录内的 `Audio`）。
    async fn music_album_stats_for_items(
        &self,
        root_ids: &[i64],
        albums: Vec<LibraryItem>,
    ) -> Result<Vec<MusicAlbumStats>, StorageError> {
        if albums.is_empty() {
            return Ok(Vec::new());
        }
        let album_ids: Vec<i64> = albums.iter().map(|album| album.id).collect();
        let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT parent_id, COUNT(*), COALESCE(SUM(MAX(COALESCE(duration_ticks, 0), 0) / 10000000), 0) \
             FROM library_items WHERE item_type = 'Audio' AND ",
        );
        push_root_filter(&mut builder, "root_id", root_ids);
        builder.push(" AND parent_id IN (");
        push_int_list(&mut builder, &album_ids);
        builder.push(") GROUP BY parent_id");
        let rows: Vec<(i64, i64, i64)> = builder
            .build_query_as()
            .fetch_all(self.pools.read())
            .await?;
        let mut stats: HashMap<i64, (i64, i64)> = rows
            .into_iter()
            .map(|(album_id, song_count, duration_seconds)| {
                (album_id, (song_count, duration_seconds))
            })
            .collect();
        Ok(albums
            .into_iter()
            .map(|album| {
                let (song_count, duration_seconds) = stats.remove(&album.id).unwrap_or((0, 0));
                MusicAlbumStats {
                    album,
                    song_count,
                    duration_seconds,
                }
            })
            .collect())
    }
}

fn push_int_list(builder: &mut QueryBuilder<'_, sqlx::Sqlite>, ids: &[i64]) {
    for (index, id) in ids.iter().enumerate() {
        if index > 0 {
            builder.push(", ");
        }
        builder.push_bind(*id);
    }
}

fn push_root_filter(builder: &mut QueryBuilder<'_, sqlx::Sqlite>, column: &str, root_ids: &[i64]) {
    builder.push(column).push(" IN (");
    push_int_list(builder, root_ids);
    builder.push(")");
}

fn push_album_filters<'a>(
    builder: &mut QueryBuilder<'a, sqlx::Sqlite>,
    query: &MusicAlbumListQuery<'a>,
) {
    if let Some(from_year) = query.from_year {
        builder
            .push(" AND year IS NOT NULL AND year >= ")
            .push_bind(from_year);
    }
    if let Some(to_year) = query.to_year {
        builder
            .push(" AND year IS NOT NULL AND year <= ")
            .push_bind(to_year);
    }
    if let Some(genre) = query.genre_lowercase {
        builder.push(" AND genres_lower = ").push_bind(genre);
    }
}

fn music_like_pattern(needle_lowercase: &str) -> String {
    let mut escaped = String::with_capacity(needle_lowercase.len() + 2);
    escaped.push('%');
    for character in needle_lowercase.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped.push('%');
    escaped
}

fn push_recursive_prefix(
    builder: &mut QueryBuilder<'_, sqlx::Sqlite>,
    recursive_parent: Option<i64>,
) {
    if let Some(parent_id) = recursive_parent {
        builder
            .push("WITH RECURSIVE descendants(id) AS (SELECT id FROM library_items WHERE parent_id = ")
            .push_bind(parent_id)
            .push(" UNION ALL SELECT c.id FROM library_items c JOIN descendants d ON c.parent_id = d.id) ");
    }
}

fn push_conditions(
    builder: &mut QueryBuilder<'_, sqlx::Sqlite>,
    filter: &LibraryItemFilter,
    recursive_parent: Option<i64>,
) {
    if !filter.include_missing {
        builder.push(" AND missing_since IS NULL");
        builder.push(VISIBLE_CONTAINER_FILTER);
    }
    if let Some(root_ids) = &filter.root_ids {
        push_in_i64(builder, "root_id", root_ids);
    }
    if recursive_parent.is_some() {
        builder.push(" AND id IN (SELECT id FROM descendants)");
    } else if let Some(parent_id) = filter.parent_id {
        builder.push(" AND parent_id = ").push_bind(parent_id);
    } else if filter.top_level_only {
        builder.push(" AND parent_id IS NULL");
    }
    if !filter.item_types.is_empty() {
        builder.push(" AND item_type IN (");
        for (index, item_type) in filter.item_types.iter().enumerate() {
            if index > 0 {
                builder.push(", ");
            }
            builder.push_bind(item_type.as_str().to_owned());
        }
        builder.push(")");
    }
    if let Some(search) = filter.search.as_deref() {
        let trimmed = search.trim();
        if !trimmed.is_empty() {
            let pattern = format!("%{}%", escape_like(trimmed));
            builder
                .push(" AND (title LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR COALESCE(original_title, '') LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR sort_title LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR COALESCE(artist, '') LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR COALESCE(album_artist, '') LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\' OR COALESCE(narrator, '') LIKE ")
                .push_bind(pattern)
                .push(" ESCAPE '\\')");
        }
    }
    if let Some(min_updated_at) = filter.min_updated_at {
        builder
            .push(" AND updated_at >= ")
            .push_bind(min_updated_at);
    }
}

fn push_in_i64(builder: &mut QueryBuilder<'_, sqlx::Sqlite>, column: &str, values: &[i64]) {
    builder.push(" AND ").push(column).push(" IN (");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            builder.push(", ");
        }
        builder.push_bind(*value);
    }
    builder.push(")");
}

fn escape_like(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for character in raw.chars() {
        match character {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(character);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}

fn map_unique_conflict(error: sqlx::Error, message: &str) -> StorageError {
    match &error {
        sqlx::Error::Database(database_error) if database_error.is_unique_violation() => {
            StorageError::Conflict(message.to_owned())
        }
        _ => StorageError::Database(error),
    }
}

fn root_from_row(row: &SqliteRow) -> Result<LibraryRoot, StorageError> {
    let kind_raw: String = row.try_get("kind")?;
    let kind = LibraryRootKind::parse(&kind_raw).ok_or_else(|| {
        StorageError::InvalidData(format!("invalid library root kind: {kind_raw}"))
    })?;
    let hosts_json: String = row.try_get("strm_allowed_hosts_json")?;
    let strm_allowed_hosts: Vec<String> = serde_json::from_str(&hosts_json).map_err(|error| {
        StorageError::InvalidData(format!("invalid strm_allowed_hosts_json: {error}"))
    })?;
    Ok(LibraryRoot {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind,
        path: row.try_get("path")?,
        strm_enabled: row.try_get("strm_enabled")?,
        strm_allowed_hosts,
        enabled: row.try_get("enabled")?,
        root_dev: row.try_get("root_dev")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn item_from_row(row: &SqliteRow) -> Result<LibraryItem, StorageError> {
    let item_type_raw: String = row.try_get("item_type")?;
    let item_type = LibraryItemType::parse(&item_type_raw).ok_or_else(|| {
        StorageError::InvalidData(format!("invalid library item type: {item_type_raw}"))
    })?;
    let streams_json: String = row.try_get("media_streams_json")?;
    let media_streams: Vec<MediaStream> = serde_json::from_str(&streams_json).map_err(|error| {
        StorageError::InvalidData(format!("invalid media_streams_json: {error}"))
    })?;
    let chapters_json: String = row.try_get("chapters_json")?;
    let chapters: Vec<Chapter> = serde_json::from_str(&chapters_json)
        .map_err(|error| StorageError::InvalidData(format!("invalid chapters_json: {error}")))?;
    let markers_json: String = row.try_get("markers_json")?;
    let markers: Markers = serde_json::from_str(&markers_json)
        .map_err(|error| StorageError::InvalidData(format!("invalid markers_json: {error}")))?;
    Ok(LibraryItem {
        id: row.try_get("id")?,
        root_id: row.try_get("root_id")?,
        parent_id: row.try_get("parent_id")?,
        item_type,
        title: row.try_get("title")?,
        sort_title: row.try_get("sort_title")?,
        original_title: row.try_get("original_title")?,
        overview: row.try_get("overview")?,
        year: row.try_get("year")?,
        premiere_date: row.try_get("premiere_date")?,
        season_number: row.try_get("season_number")?,
        episode_number: row.try_get("episode_number")?,
        tmdb_id: row.try_get("tmdb_id")?,
        douban_id: row.try_get("douban_id")?,
        imdb_id: row.try_get("imdb_id")?,
        path: row.try_get("path")?,
        is_strm: row.try_get("is_strm")?,
        container: row.try_get("container")?,
        file_size: row.try_get("file_size")?,
        file_mtime: row.try_get("file_mtime")?,
        duration_ticks: row.try_get("duration_ticks")?,
        media_streams,
        chapters,
        markers,
        markers_locked: row.try_get("markers_locked")?,
        metadata_locked: row.try_get("metadata_locked")?,
        poster_path: row.try_get("poster_path")?,
        backdrop_path: row.try_get("backdrop_path")?,
        poster_url: row.try_get("poster_url")?,
        backdrop_url: row.try_get("backdrop_url")?,
        etag: row.try_get("etag")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        artist: row.try_get("artist")?,
        album_artist: row.try_get("album_artist")?,
        narrator: row.try_get("narrator")?,
        genre: row.try_get("genre")?,
        bitrate_kbps: row.try_get("bitrate_kbps")?,
        source_dev: row.try_get("source_dev")?,
        source_ino: row.try_get("source_ino")?,
        downloader_id: row.try_get("downloader_id")?,
        torrent_hash: row.try_get("torrent_hash")?,
        missing_since: row.try_get("missing_since")?,
    })
}

/// 托管外挂字幕记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LibrarySubtitle {
    /// 自增主键。
    pub id: i64,
    /// 所属媒体条目。
    pub item_id: i64,
    /// 托管存储文件名（仅 `{uuid}.{ext}`，绝不含路径分隔符）。
    pub stored_name: String,
    /// 字幕格式（`ass` / `ssa` / `srt` / `vtt` / `sup`）。
    pub format: String,
    /// 语言标签。
    pub language: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 是否默认字幕。
    pub is_default: bool,
    /// 是否强制字幕。
    pub is_forced: bool,
    /// 文件大小（字节）。
    pub file_size: i64,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
}

/// 新增托管外挂字幕的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLibrarySubtitle {
    /// 所属媒体条目。
    pub item_id: i64,
    /// 托管存储文件名（仅 `{uuid}.{ext}`）。
    pub stored_name: String,
    /// 字幕格式。
    pub format: String,
    /// 语言标签。
    pub language: Option<String>,
    /// 标题。
    pub title: Option<String>,
    /// 是否默认字幕。
    pub is_default: bool,
    /// 是否强制字幕。
    pub is_forced: bool,
    /// 文件大小（字节）。
    pub file_size: i64,
}

/// 托管外挂字幕部分更新补丁。
///
/// `language` / `title` 使用双层 `Option`：`None` 表示保持原值，`Some(None)` 表示清空。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibrarySubtitlePatch {
    /// 新语言标签。
    pub language: Option<Option<String>>,
    /// 新标题。
    pub title: Option<Option<String>>,
    /// 新默认标记。
    pub is_default: Option<bool>,
    /// 新强制标记。
    pub is_forced: Option<bool>,
}

/// 托管外挂字幕仓储。
#[derive(Debug, Clone)]
pub struct LibrarySubtitleRepo {
    pools: DbPools,
}

impl LibrarySubtitleRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 列出指定条目的全部托管字幕（按 ID 升序）。
    pub async fn list_subtitles(&self, item_id: i64) -> Result<Vec<LibrarySubtitle>, StorageError> {
        let rows = sqlx::query(
            "SELECT id, item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at FROM library_subtitles WHERE item_id = ? ORDER BY id ASC",
        )
        .bind(item_id)
        .fetch_all(self.pools.read())
        .await?;
        rows.iter().map(subtitle_from_row).collect()
    }

    /// 按 ID 查询托管字幕。
    pub async fn get_subtitle(&self, id: i64) -> Result<Option<LibrarySubtitle>, StorageError> {
        let row = sqlx::query(
            "SELECT id, item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at FROM library_subtitles WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(self.pools.read())
        .await?;
        row.as_ref().map(subtitle_from_row).transpose()
    }

    /// 新增托管字幕；`is_default = true` 时在同一事务内取消该条目其他托管字幕的默认标记。
    pub async fn create_subtitle(
        &self,
        subtitle: &NewLibrarySubtitle,
    ) -> Result<LibrarySubtitle, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        if subtitle.is_default {
            sqlx::query("UPDATE library_subtitles SET is_default = 0 WHERE item_id = ?")
                .bind(subtitle.item_id)
                .execute(&mut *tx)
                .await?;
        }
        let now = unix_now();
        let result = sqlx::query(
            "INSERT INTO library_subtitles (item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(subtitle.item_id)
        .bind(&subtitle.stored_name)
        .bind(&subtitle.format)
        .bind(&subtitle.language)
        .bind(&subtitle.title)
        .bind(subtitle.is_default)
        .bind(subtitle.is_forced)
        .bind(subtitle.file_size)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|error| map_unique_conflict(error, "library subtitle already exists"))?;
        let row = sqlx::query(
            "SELECT id, item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at FROM library_subtitles WHERE id = ?",
        )
        .bind(result.last_insert_rowid())
        .fetch_one(&mut *tx)
        .await?;
        let created = subtitle_from_row(&row)?;
        tx.commit().await?;
        Ok(created)
    }

    /// 部分更新托管字幕；不存在返回 `None`。设为默认时取消同条目其他字幕默认标记。
    pub async fn update_subtitle(
        &self,
        id: i64,
        patch: &LibrarySubtitlePatch,
    ) -> Result<Option<LibrarySubtitle>, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query(
            "SELECT id, item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at FROM library_subtitles WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let existing = subtitle_from_row(&row)?;
        let language = match &patch.language {
            Some(value) => value.clone(),
            None => existing.language.clone(),
        };
        let title = match &patch.title {
            Some(value) => value.clone(),
            None => existing.title.clone(),
        };
        let is_default = patch.is_default.unwrap_or(existing.is_default);
        let is_forced = patch.is_forced.unwrap_or(existing.is_forced);
        if is_default && patch.is_default == Some(true) {
            sqlx::query(
                "UPDATE library_subtitles SET is_default = 0 WHERE item_id = ? AND id <> ?",
            )
            .bind(existing.item_id)
            .bind(existing.id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE library_subtitles SET language = ?, title = ?, is_default = ?, is_forced = ? WHERE id = ?",
        )
        .bind(&language)
        .bind(&title)
        .bind(is_default)
        .bind(is_forced)
        .bind(existing.id)
        .execute(&mut *tx)
        .await?;
        let updated = sqlx::query(
            "SELECT id, item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at FROM library_subtitles WHERE id = ?",
        )
        .bind(existing.id)
        .fetch_one(&mut *tx)
        .await?;
        let updated = subtitle_from_row(&updated)?;
        tx.commit().await?;
        Ok(Some(updated))
    }

    /// 删除托管字幕记录并返回被删除的行（调用方据此安全删除物理文件）。
    pub async fn delete_subtitle(&self, id: i64) -> Result<Option<LibrarySubtitle>, StorageError> {
        let mut tx = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query(
            "SELECT id, item_id, stored_name, format, language, title, is_default, is_forced, file_size, created_at FROM library_subtitles WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let existing = subtitle_from_row(&row)?;
        sqlx::query("DELETE FROM library_subtitles WHERE id = ?")
            .bind(existing.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(existing))
    }
}

fn subtitle_from_row(row: &SqliteRow) -> Result<LibrarySubtitle, StorageError> {
    Ok(LibrarySubtitle {
        id: row.try_get("id")?,
        item_id: row.try_get("item_id")?,
        stored_name: row.try_get("stored_name")?,
        format: row.try_get("format")?,
        language: row.try_get("language")?,
        title: row.try_get("title")?,
        is_default: row.try_get("is_default")?,
        is_forced: row.try_get("is_forced")?,
        file_size: row.try_get("file_size")?,
        created_at: row.try_get("created_at")?,
    })
}

/// 虚拟 TMDB 剧集节点路径（按 `(root_id, tmdb_id)` 聚合）。
#[must_use]
pub fn virtual_series_path(tmdb_id: &str) -> String {
    format!("virtual://series/tmdb/{tmdb_id}")
}

/// 虚拟 TMDB 季节点路径（按 `(root_id, tmdb_id, season_number)` 聚合）。
#[must_use]
pub fn virtual_season_path(tmdb_id: &str, season_number: i64) -> String {
    format!("virtual://season/tmdb/{tmdb_id}/{season_number}")
}

/// 用户播放状态记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UserPlayState {
    /// 用户 ID。
    pub user_id: i64,
    /// 条目 ID。
    pub item_id: i64,
    /// 播放位置（100ns ticks）。
    pub position_ticks: i64,
    /// 是否已播放完成。
    pub played: bool,
    /// 累计播放次数。
    pub play_count: i64,
    /// 最近播放时间（Unix 秒）。
    pub last_played_at: Option<i64>,
    /// 更新时间（Unix 秒）。
    pub updated_at: i64,
}

/// 续播列表条目：媒体条目 + 对应用户播放状态。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResumeEntry {
    /// 媒体条目。
    pub item: LibraryItem,
    /// 用户播放状态。
    pub state: UserPlayState,
}

/// 用户播放状态仓储。
#[derive(Debug, Clone)]
pub struct PlayStateRepo {
    pools: DbPools,
}

impl PlayStateRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 查询指定用户对指定条目的播放状态。
    pub async fn get(
        &self,
        user_id: i64,
        item_id: i64,
    ) -> Result<Option<UserPlayState>, StorageError> {
        let row = sqlx::query(
            "SELECT user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at FROM user_play_states WHERE user_id = ? AND item_id = ?",
        )
        .bind(user_id)
        .bind(item_id)
        .fetch_optional(self.pools.read())
        .await?;
        row.as_ref().map(play_state_from_row).transpose()
    }

    /// 批量查询指定用户对一组条目的播放状态（缺失条目不出现在结果中）。
    ///
    /// 每批最多绑定 500 个条目 ID（外加 user_id 共 501 个变量），兼容 999 变量上限的
    /// SQLite 构建；调用方传入任意长度的列表都不会触发变量上限错误。
    pub async fn list_for_items(
        &self,
        user_id: i64,
        item_ids: &[i64],
    ) -> Result<HashMap<i64, UserPlayState>, StorageError> {
        let mut states = HashMap::new();
        for chunk in item_ids.chunks(500) {
            let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at FROM user_play_states WHERE user_id = ",
            );
            builder.push_bind(user_id).push(" AND item_id IN (");
            for (index, item_id) in chunk.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                builder.push_bind(*item_id);
            }
            builder.push(")");
            let rows = builder.build().fetch_all(self.pools.read()).await?;
            for row in &rows {
                let state = play_state_from_row(row)?;
                states.insert(state.item_id, state);
            }
        }
        Ok(states)
    }

    /// 上报播放进度（`None` 或负数均视为未提供位置并保留已有位置；保留已播放标记与播放次数，更新最近播放时间）。
    pub async fn upsert_progress(
        &self,
        user_id: i64,
        item_id: i64,
        position_ticks: Option<i64>,
    ) -> Result<UserPlayState, StorageError> {
        let now = unix_now();
        let position_ticks = position_ticks.filter(|ticks| *ticks >= 0);
        sqlx::query(
            "INSERT INTO user_play_states (user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at) VALUES (?, ?, COALESCE(?, 0), 0, 0, ?, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET position_ticks = COALESCE(?, user_play_states.position_ticks), last_played_at = excluded.last_played_at, updated_at = excluded.updated_at",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(position_ticks)
        .bind(now)
        .bind(now)
        .bind(position_ticks)
        .execute(self.pools.write())
        .await?;
        self.get(user_id, item_id)
            .await?
            .ok_or_else(|| StorageError::NotFound("play state".to_owned()))
    }

    /// 标记已播放（播放次数 +1、位置清零）或取消已播放标记（位置清零）。
    pub async fn set_played(
        &self,
        user_id: i64,
        item_id: i64,
        played: bool,
    ) -> Result<UserPlayState, StorageError> {
        let now = unix_now();
        if played {
            sqlx::query(
                "INSERT INTO user_play_states (user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at) VALUES (?, ?, 0, 1, 1, ?, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET played = 1, play_count = user_play_states.play_count + 1, position_ticks = 0, last_played_at = excluded.last_played_at, updated_at = excluded.updated_at",
            )
            .bind(user_id)
            .bind(item_id)
            .bind(now)
            .bind(now)
            .execute(self.pools.write())
            .await?;
        } else {
            sqlx::query(
                "INSERT INTO user_play_states (user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at) VALUES (?, ?, 0, 0, 0, NULL, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET played = 0, position_ticks = 0, updated_at = excluded.updated_at",
            )
            .bind(user_id)
            .bind(item_id)
            .bind(now)
            .execute(self.pools.write())
            .await?;
        }
        self.get(user_id, item_id)
            .await?
            .ok_or_else(|| StorageError::NotFound("play state".to_owned()))
    }

    /// 列出指定用户最近播放过的条目（按最近播放时间倒序，含已播放完成项）。
    pub async fn list_recent(
        &self,
        user_id: i64,
        limit: u64,
    ) -> Result<Vec<UserPlayState>, StorageError> {
        let limit = i64::try_from(limit.clamp(1, 1000)).unwrap_or(100);
        let rows = sqlx::query(
            "SELECT user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at FROM user_play_states WHERE user_id = ? AND last_played_at IS NOT NULL AND EXISTS (SELECT 1 FROM library_items i WHERE i.id = user_play_states.item_id AND i.missing_since IS NULL) ORDER BY last_played_at DESC, item_id ASC LIMIT ?",
        )
        .bind(user_id)
        .bind(limit)
        .fetch_all(self.pools.read())
        .await?;
        rows.iter().map(play_state_from_row).collect()
    }

    /// 返回续播列表（未完成且位置大于 0，按最近播放时间倒序）。
    ///
    /// 仅返回位于非 `audiobooks` 根目录中的 Movie/Episode/Audio 条目：有声书根目录下的
    /// `Audio` 子条目属于 Audiobookshelf 协议面，绝不能混入 Emby 续播列表，也不能占用
    /// Emby 的 `limit` 名额。
    pub async fn list_resume(
        &self,
        user_id: i64,
        limit: u64,
    ) -> Result<Vec<ResumeEntry>, StorageError> {
        let limit = i64::try_from(limit.clamp(1, 1000)).unwrap_or(100);
        let mut sql = String::from("SELECT ");
        for column in ITEM_COLUMNS.split(", ") {
            sql.push_str("i.");
            sql.push_str(column);
            sql.push_str(", ");
        }
        sql.push_str("p.user_id AS ps_user_id, p.position_ticks AS ps_position_ticks, p.played AS ps_played, p.play_count AS ps_play_count, p.last_played_at AS ps_last_played_at, p.updated_at AS ps_updated_at FROM user_play_states p JOIN library_items i ON i.id = p.item_id JOIN library_roots r ON r.id = i.root_id WHERE p.user_id = ? AND p.played = 0 AND p.position_ticks > 0 AND i.missing_since IS NULL AND i.item_type IN ('Movie', 'Episode', 'Audio') AND r.kind != 'audiobooks' ORDER BY COALESCE(p.last_played_at, 0) DESC, i.id ASC LIMIT ?");
        let rows = sqlx::query(&sql)
            .bind(user_id)
            .bind(limit)
            .fetch_all(self.pools.read())
            .await?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in &rows {
            let item = item_from_row(row)?;
            let state = UserPlayState {
                user_id: row.try_get("ps_user_id")?,
                item_id: item.id,
                position_ticks: row.try_get("ps_position_ticks")?,
                played: row.try_get("ps_played")?,
                play_count: row.try_get("ps_play_count")?,
                last_played_at: row.try_get("ps_last_played_at")?,
                updated_at: row.try_get("ps_updated_at")?,
            };
            entries.push(ResumeEntry { item, state });
        }
        Ok(entries)
    }
}

fn play_state_from_row(row: &SqliteRow) -> Result<UserPlayState, StorageError> {
    Ok(UserPlayState {
        user_id: row.try_get("user_id")?,
        item_id: row.try_get("item_id")?,
        position_ticks: row.try_get("position_ticks")?,
        played: row.try_get("played")?,
        play_count: row.try_get("play_count")?,
        last_played_at: row.try_get("last_played_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// 对外可见的 Emby 会话用户快照（不含密码哈希/OTP 等敏感字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmbyUser {
    /// 用户 ID。
    pub id: i64,
    /// 用户名。
    pub name: String,
    /// 是否激活。
    pub is_active: bool,
    /// 是否超级管理员。
    pub is_superuser: bool,
    /// 当前令牌版本。
    pub token_version: i64,
    /// 头像。
    pub avatar: Option<String>,
}

/// Emby 会话记录（仅含令牌摘要，绝不保存明文令牌）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EmbySession {
    /// 自增主键。
    pub id: i64,
    /// 用户 ID。
    pub user_id: i64,
    /// 令牌 SHA-256 十六进制摘要。
    pub token_hash: String,
    /// 签发时的用户令牌版本。
    pub token_version: i64,
    /// 客户端名称。
    pub client_name: Option<String>,
    /// 设备 ID。
    pub device_id: Option<String>,
    /// 设备名称。
    pub device_name: Option<String>,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近活跃时间（Unix 秒）。
    pub last_active_at: i64,
    /// 过期时间（Unix 秒）。
    pub expires_at: i64,
}

/// 签发 Emby 会话的输入。
#[derive(Debug, Clone)]
pub struct NewEmbySession {
    /// 用户 ID。
    pub user_id: i64,
    /// 用户当前令牌版本。
    pub token_version: i64,
    /// 客户端名称。
    pub client_name: Option<String>,
    /// 设备 ID。
    pub device_id: Option<String>,
    /// 设备名称。
    pub device_name: Option<String>,
    /// 有效期（秒）。
    pub ttl_secs: i64,
}

/// 一次性返回的已签发会话（`token` 为明文，仅此一次可见）。
#[derive(Clone)]
pub struct IssuedEmbySession {
    /// 明文访问令牌。
    pub token: String,
    /// 持久化的会话记录（仅含摘要）。
    pub session: EmbySession,
}

impl std::fmt::Debug for IssuedEmbySession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedEmbySession")
            .field("token", &omni_core::REDACTED)
            .field("session", &self.session)
            .finish()
    }
}

/// 校验通过后的会话与用户快照。
#[derive(Debug, Clone)]
pub struct AuthenticatedEmbySession {
    /// 会话记录。
    pub session: EmbySession,
    /// 用户快照。
    pub user: EmbyUser,
}

/// Emby 会话仓储：签发/校验/撤销。
#[derive(Debug, Clone)]
pub struct EmbySessionRepo {
    pools: DbPools,
}

impl EmbySessionRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 签发新会话：返回一次性明文令牌，数据库仅保存 SHA-256 摘要。
    pub async fn issue(&self, new: &NewEmbySession) -> Result<IssuedEmbySession, StorageError> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| {
            StorageError::InvalidData(format!("token generation failed: {error}"))
        })?;
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let token_hash = sha256_hex(token.as_bytes());
        let now = unix_now();
        let expires_at = now.saturating_add(new.ttl_secs.max(1));
        let result = sqlx::query(
            "INSERT INTO emby_sessions (user_id, token_hash, token_version, client_name, device_id, device_name, created_at, last_active_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new.user_id)
        .bind(&token_hash)
        .bind(new.token_version)
        .bind(&new.client_name)
        .bind(&new.device_id)
        .bind(&new.device_name)
        .bind(now)
        .bind(now)
        .bind(expires_at)
        .execute(self.pools.write())
        .await?;
        let session = self
            .get_by_id(result.last_insert_rowid())
            .await?
            .ok_or_else(|| StorageError::NotFound("emby session".to_owned()))?;
        Ok(IssuedEmbySession { token, session })
    }

    /// 按 ID 查询会话。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<EmbySession>, StorageError> {
        let sql = format!("SELECT {SESSION_COLUMNS} FROM emby_sessions WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(session_from_row).transpose()
    }

    /// 校验明文令牌：联查 `users.is_active` 与 `users.token_version`，并检查过期时间。
    ///
    /// 用户改密、登出、停用（`token_version` 递增或 `is_active = 0`）后旧会话立即失效。
    pub async fn authenticate(
        &self,
        token: &str,
    ) -> Result<Option<AuthenticatedEmbySession>, StorageError> {
        if token.is_empty() || token.len() > 512 {
            return Ok(None);
        }
        let token_hash = sha256_hex(token.as_bytes());
        let row = sqlx::query(
            "SELECT s.id, s.user_id, s.token_hash, s.token_version, s.client_name, s.device_id, s.device_name, s.created_at, s.last_active_at, s.expires_at, u.name AS user_name, u.is_active AS user_is_active, u.is_superuser AS user_is_superuser, u.token_version AS user_token_version, u.avatar AS user_avatar, u.is_otp AS user_is_otp FROM emby_sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(self.pools.read())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let session = EmbySession {
            id: row.try_get("id")?,
            user_id: row.try_get("user_id")?,
            token_hash: row.try_get("token_hash")?,
            token_version: row.try_get("token_version")?,
            client_name: row.try_get("client_name")?,
            device_id: row.try_get("device_id")?,
            device_name: row.try_get("device_name")?,
            created_at: row.try_get("created_at")?,
            last_active_at: row.try_get("last_active_at")?,
            expires_at: row.try_get("expires_at")?,
        };
        let user = EmbyUser {
            id: session.user_id,
            name: row.try_get("user_name")?,
            is_active: row.try_get("user_is_active")?,
            is_superuser: row.try_get("user_is_superuser")?,
            token_version: row.try_get("user_token_version")?,
            avatar: row.try_get("user_avatar")?,
        };
        let is_otp: bool = row.try_get("user_is_otp")?;
        let now = unix_now();
        if session.expires_at <= now
            || !user.is_active
            || is_otp
            || session.token_version != user.token_version
        {
            return Ok(None);
        }
        sqlx::query("UPDATE emby_sessions SET last_active_at = ? WHERE id = ?")
            .bind(now)
            .bind(session.id)
            .execute(self.pools.write())
            .await?;
        let session = EmbySession {
            last_active_at: now,
            ..session
        };
        Ok(Some(AuthenticatedEmbySession { session, user }))
    }

    /// 撤销单个令牌（登出）。
    pub async fn revoke(&self, token: &str) -> Result<bool, StorageError> {
        let token_hash = sha256_hex(token.as_bytes());
        let result = sqlx::query("DELETE FROM emby_sessions WHERE token_hash = ?")
            .bind(token_hash)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 撤销某用户的全部会话。
    pub async fn revoke_user(&self, user_id: i64) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM emby_sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected())
    }

    /// 清理所有已过期会话。
    pub async fn prune_expired(&self) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM emby_sessions WHERE expires_at <= ?")
            .bind(unix_now())
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected())
    }

    /// 限制单用户最多保留 `max_sessions` 个活跃会话，超出时删除最旧会话。
    ///
    /// 按 `created_at DESC, id DESC` 保留最新的 `max_sessions` 行；返回删除行数。
    pub async fn trim_user_sessions(
        &self,
        user_id: i64,
        max_sessions: usize,
    ) -> Result<u64, StorageError> {
        let keep = i64::try_from(max_sessions).unwrap_or(i64::MAX);
        let result = sqlx::query(
            "DELETE FROM emby_sessions WHERE user_id = ? AND id NOT IN (SELECT id FROM emby_sessions WHERE user_id = ? ORDER BY created_at DESC, id DESC LIMIT ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(keep)
        .execute(self.pools.write())
        .await?;
        Ok(result.rows_affected())
    }
}

fn session_from_row(row: &SqliteRow) -> Result<EmbySession, StorageError> {
    Ok(EmbySession {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        token_hash: row.try_get("token_hash")?,
        token_version: row.try_get("token_version")?,
        client_name: row.try_get("client_name")?,
        device_id: row.try_get("device_id")?,
        device_name: row.try_get("device_name")?,
        created_at: row.try_get("created_at")?,
        last_active_at: row.try_get("last_active_at")?,
        expires_at: row.try_get("expires_at")?,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// Subsonic 隔离凭据的公开元数据（不含 API Key 明文、password 密文或明文）。
#[derive(Clone, PartialEq, Eq)]
pub struct SubsonicCredential {
    /// 用户 ID。
    pub user_id: i64,
    /// 一次性展示的 `opsub_...` API Key 的 SHA-256 十六进制摘要。
    pub api_key_hash: String,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近轮换时间（Unix 秒）。
    pub updated_at: i64,
}

impl std::fmt::Debug for SubsonicCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SubsonicCredential")
            .field("user_id", &self.user_id)
            .field("api_key_hash", &omni_core::REDACTED)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 每用户隔离的 Subsonic 凭据仓储。
///
/// `app_password` 仅用于传统 Subsonic MD5+salt 认证，使用
/// [`CredentialVault`] 以 AAD `subsonic_credentials:app_password_enc:{user_id}`
/// 加密存储；用户主登录 password 永不进入本表。
#[derive(Clone)]
pub struct SubsonicCredentialRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl std::fmt::Debug for SubsonicCredentialRepo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SubsonicCredentialRepo")
            .field("vault", &self.vault)
            .finish_non_exhaustive()
    }
}

impl SubsonicCredentialRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 查询用户是否已配置 Subsonic 凭据（只返回公开元数据）。
    pub async fn get(&self, user_id: i64) -> Result<Option<SubsonicCredential>, StorageError> {
        let row = sqlx::query(
            "SELECT user_id, api_key_hash, created_at, updated_at FROM subsonic_credentials WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(self.pools.read())
        .await?;
        row.as_ref().map(subsonic_credential_from_row).transpose()
    }

    /// 生成或轮换隔离凭据：API Key 仅存 SHA-256 摘要，`app_password` 以 AAD 绑定
    /// `user_id` 的 AEAD 密文存储；保留原 `created_at`。
    pub async fn upsert(
        &self,
        user_id: i64,
        api_key_hash: &str,
        app_password: &str,
    ) -> Result<SubsonicCredential, StorageError> {
        let encrypted = self.vault.encrypt_field(
            "subsonic_credentials",
            "app_password_enc",
            user_id,
            app_password,
        )?;
        let now = unix_now();
        sqlx::query(
            "INSERT INTO subsonic_credentials (user_id, api_key_hash, app_password_enc, created_at, updated_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(user_id) DO UPDATE SET api_key_hash = excluded.api_key_hash, app_password_enc = excluded.app_password_enc, updated_at = MAX(excluded.updated_at, subsonic_credentials.updated_at + 1)",
        )
        .bind(user_id)
        .bind(api_key_hash)
        .bind(&encrypted)
        .bind(now)
        .bind(now)
        .execute(self.pools.write())
        .await
        .map_err(|error| map_unique_conflict(error, "subsonic api key already exists"))?;
        self.get(user_id)
            .await?
            .ok_or_else(|| StorageError::NotFound("subsonic credentials".to_owned()))
    }

    /// 撤销用户全部 Subsonic 凭据（API Key 与隔离 password 立即失效）。
    pub async fn delete(&self, user_id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM subsonic_credentials WHERE user_id = ?")
            .bind(user_id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按 API Key 的 SHA-256 摘要查找所属用户。
    pub async fn find_user_id_by_api_key_hash(
        &self,
        api_key_hash: &str,
    ) -> Result<Option<i64>, StorageError> {
        let user_id: Option<i64> =
            sqlx::query_scalar("SELECT user_id FROM subsonic_credentials WHERE api_key_hash = ?")
                .bind(api_key_hash)
                .fetch_optional(self.pools.read())
                .await?;
        Ok(user_id)
    }

    /// 解密用户的隔离 `app_password`（仅用于传统 Subsonic MD5+salt 认证）。
    pub async fn get_decrypted_app_password(
        &self,
        user_id: i64,
    ) -> Result<Option<String>, StorageError> {
        let encrypted: Option<String> = sqlx::query_scalar(
            "SELECT app_password_enc FROM subsonic_credentials WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(self.pools.read())
        .await?;
        let Some(encrypted) = encrypted else {
            return Ok(None);
        };
        let decrypted = self.vault.decrypt_field(
            "subsonic_credentials",
            "app_password_enc",
            user_id,
            &encrypted,
        )?;
        Ok(Some(decrypted))
    }
}

fn subsonic_credential_from_row(row: &SqliteRow) -> Result<SubsonicCredential, StorageError> {
    Ok(SubsonicCredential {
        user_id: row.try_get("user_id")?,
        api_key_hash: row.try_get("api_key_hash")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// 音乐收藏（Subsonic star）仓储：严格按 `user_id` 隔离。
#[derive(Debug, Clone)]
pub struct SubsonicStarRepo {
    pools: DbPools,
}

impl SubsonicStarRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 收藏条目（重复收藏保持首次时间或刷新为当前时间，幂等）。
    pub async fn star(&self, user_id: i64, item_id: i64) -> Result<(), StorageError> {
        let now = unix_now();
        sqlx::query(
            "INSERT INTO subsonic_stars (user_id, item_id, starred_at) VALUES (?, ?, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET starred_at = excluded.starred_at",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(now)
        .execute(self.pools.write())
        .await?;
        Ok(())
    }

    /// 取消收藏；返回是否确有删除。
    pub async fn unstar(&self, user_id: i64, item_id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM subsonic_stars WHERE user_id = ? AND item_id = ?")
            .bind(user_id)
            .bind(item_id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 判断条目是否已被该用户收藏。
    pub async fn is_starred(&self, user_id: i64, item_id: i64) -> Result<bool, StorageError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM subsonic_stars WHERE user_id = ? AND item_id = ?",
        )
        .bind(user_id)
        .bind(item_id)
        .fetch_one(self.pools.read())
        .await?;
        Ok(count > 0)
    }

    /// 列出该用户收藏的全部条目 ID（最近收藏在前）。
    pub async fn list_for_user(&self, user_id: i64) -> Result<Vec<i64>, StorageError> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT item_id FROM subsonic_stars WHERE user_id = ? ORDER BY starred_at DESC, item_id ASC",
        )
        .bind(user_id)
        .fetch_all(self.pools.read())
        .await?;
        Ok(ids)
    }
}

/// Audiobookshelf 会话默认有效期（30 天）。
pub const DEFAULT_ABS_SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;
/// 单用户最多保留的活跃 Audiobookshelf 会话数。
pub const MAX_ABS_SESSIONS_PER_USER: usize = 32;

/// Audiobookshelf 会话记录（仅含令牌摘要，绝不保存明文令牌）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AbsSession {
    /// 自增主键。
    pub id: i64,
    /// 用户 ID。
    pub user_id: i64,
    /// 令牌 SHA-256 十六进制摘要。
    pub token_hash: String,
    /// 签发时的用户令牌版本。
    pub token_version: i64,
    /// 过期时间（Unix 秒）。
    pub expires_at: i64,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
}

/// 签发 Audiobookshelf 会话的输入。
#[derive(Debug, Clone)]
pub struct NewAbsSession {
    /// 用户 ID。
    pub user_id: i64,
    /// 用户当前令牌版本。
    pub token_version: i64,
    /// 有效期（秒）。
    pub ttl_secs: i64,
}

/// 一次性返回的已签发 Audiobookshelf 会话。
#[derive(Clone)]
pub struct IssuedAbsSession {
    /// 明文访问令牌（仅此一次可见）。
    pub token: String,
    /// 持久化的会话记录（仅含摘要）。
    pub session: AbsSession,
}

impl std::fmt::Debug for IssuedAbsSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedAbsSession")
            .field("token", &omni_core::REDACTED)
            .field("session", &self.session)
            .finish()
    }
}

/// 校验通过后的 Audiobookshelf 会话与用户快照。
#[derive(Debug, Clone)]
pub struct AuthenticatedAbsSession {
    /// 会话记录。
    pub session: AbsSession,
    /// 用户快照。
    pub user: EmbyUser,
}

/// Audiobookshelf Bearer 会话仓储：签发/校验/撤销/清理。
#[derive(Debug, Clone)]
pub struct AbsSessionRepo {
    pools: DbPools,
}

impl AbsSessionRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 签发新会话：256-bit CSPRNG 令牌仅返回一次，数据库只保存 SHA-256 摘要。
    pub async fn issue(&self, new: &NewAbsSession) -> Result<IssuedAbsSession, StorageError> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| {
            StorageError::InvalidData(format!("token generation failed: {error}"))
        })?;
        let token = URL_SAFE_NO_PAD.encode(bytes);
        let token_hash = sha256_hex(token.as_bytes());
        let now = unix_now();
        let expires_at = now.saturating_add(new.ttl_secs.max(1));
        let result = sqlx::query(
            "INSERT INTO abs_sessions (user_id, token_hash, token_version, expires_at, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(new.user_id)
        .bind(&token_hash)
        .bind(new.token_version)
        .bind(expires_at)
        .bind(now)
        .execute(self.pools.write())
        .await?;
        let session = self
            .get_by_id(result.last_insert_rowid())
            .await?
            .ok_or_else(|| StorageError::NotFound("abs session".to_owned()))?;
        Ok(IssuedAbsSession { token, session })
    }

    /// 按 ID 查询会话。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<AbsSession>, StorageError> {
        let row = sqlx::query(
            "SELECT id, user_id, token_hash, token_version, expires_at, created_at FROM abs_sessions WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(self.pools.read())
        .await?;
        row.as_ref().map(abs_session_from_row).transpose()
    }

    /// 校验明文令牌：联查 `users.is_active` 与 `users.token_version`，并检查过期时间。
    ///
    /// 主登录改密/登出/停用（`token_version` 递增或 `is_active = 0`）后旧会话立即失效。
    pub async fn authenticate(
        &self,
        token: &str,
    ) -> Result<Option<AuthenticatedAbsSession>, StorageError> {
        if token.is_empty() || token.len() > 512 {
            return Ok(None);
        }
        let token_hash = sha256_hex(token.as_bytes());
        let row = sqlx::query(
            "SELECT s.id, s.user_id, s.token_hash, s.token_version, s.expires_at, s.created_at, u.name AS user_name, u.is_active AS user_is_active, u.is_superuser AS user_is_superuser, u.token_version AS user_token_version, u.avatar AS user_avatar, u.is_otp AS user_is_otp FROM abs_sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(self.pools.read())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let session = abs_session_from_row(&row)?;
        let user = EmbyUser {
            id: session.user_id,
            name: row.try_get("user_name")?,
            is_active: row.try_get("user_is_active")?,
            is_superuser: row.try_get("user_is_superuser")?,
            token_version: row.try_get("user_token_version")?,
            avatar: row.try_get("user_avatar")?,
        };
        let is_otp: bool = row.try_get("user_is_otp")?;
        let now = unix_now();
        if session.expires_at <= now
            || !user.is_active
            || is_otp
            || session.token_version != user.token_version
        {
            return Ok(None);
        }
        Ok(Some(AuthenticatedAbsSession { session, user }))
    }

    /// 撤销单个令牌（登出）。
    pub async fn revoke(&self, token: &str) -> Result<bool, StorageError> {
        let token_hash = sha256_hex(token.as_bytes());
        let result = sqlx::query("DELETE FROM abs_sessions WHERE token_hash = ?")
            .bind(token_hash)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 撤销某用户的全部会话。
    pub async fn revoke_user(&self, user_id: i64) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM abs_sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected())
    }

    /// 清理所有已过期会话。
    pub async fn prune_expired(&self) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM abs_sessions WHERE expires_at <= ?")
            .bind(unix_now())
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected())
    }

    /// 限制单用户最多保留 `max_sessions` 个活跃会话，超出时删除最旧会话。
    pub async fn trim_user_sessions(
        &self,
        user_id: i64,
        max_sessions: usize,
    ) -> Result<u64, StorageError> {
        let keep = i64::try_from(max_sessions).unwrap_or(i64::MAX);
        let result = sqlx::query(
            "DELETE FROM abs_sessions WHERE user_id = ? AND id NOT IN (SELECT id FROM abs_sessions WHERE user_id = ? ORDER BY created_at DESC, id DESC LIMIT ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(keep)
        .execute(self.pools.write())
        .await?;
        Ok(result.rows_affected())
    }
}

fn abs_session_from_row(row: &SqliteRow) -> Result<AbsSession, StorageError> {
    Ok(AbsSession {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        token_hash: row.try_get("token_hash")?,
        token_version: row.try_get("token_version")?,
        expires_at: row.try_get("expires_at")?,
        created_at: row.try_get("created_at")?,
    })
}

/// 有声书精确秒级续播进度记录。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AudiobookProgress {
    /// 用户 ID。
    pub user_id: i64,
    /// 有声书条目 ID。
    pub item_id: i64,
    /// 当前播放位置（秒）。
    pub current_time_secs: f64,
    /// 总时长（秒）。
    pub duration_secs: f64,
    /// 完成比例（0.0–1.0）。
    pub progress: f64,
    /// 是否已完成。
    pub is_finished: bool,
    /// 最近更新时间（Unix 毫秒）。
    pub last_update_ms: i64,
}

/// 有声书进度仓储（按 `(user_id, item_id)` 隔离）。
#[derive(Debug, Clone)]
pub struct AudiobookProgressRepo {
    pools: DbPools,
}

impl AudiobookProgressRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 查询指定用户对指定有声书的进度。
    pub async fn get(
        &self,
        user_id: i64,
        item_id: i64,
    ) -> Result<Option<AudiobookProgress>, StorageError> {
        let row = sqlx::query(
            "SELECT user_id, item_id, current_time_secs, duration_secs, progress, is_finished, last_update_ms FROM audiobook_progress WHERE user_id = ? AND item_id = ?",
        )
        .bind(user_id)
        .bind(item_id)
        .fetch_optional(self.pools.read())
        .await?;
        row.as_ref().map(audiobook_progress_from_row).transpose()
    }

    /// 列出用户全部有声书进度（最近更新在前）。
    pub async fn list_for_user(
        &self,
        user_id: i64,
    ) -> Result<Vec<AudiobookProgress>, StorageError> {
        let rows = sqlx::query(
            "SELECT user_id, item_id, current_time_secs, duration_secs, progress, is_finished, last_update_ms FROM audiobook_progress WHERE user_id = ? ORDER BY last_update_ms DESC, item_id ASC",
        )
        .bind(user_id)
        .fetch_all(self.pools.read())
        .await?;
        rows.iter().map(audiobook_progress_from_row).collect()
    }

    /// 列出用户最近更新的至多 `limit` 条有声书进度（`last_update_ms` 倒序，`item_id` 升序）。
    ///
    /// 仅按用户与条数截断，不做可见性过滤；需要「仅启用有声书根目录内条目」的调用方应使用
    /// [`Self::list_recent_visible_for_user`]。
    pub async fn list_recent_for_user(
        &self,
        user_id: i64,
        limit: usize,
    ) -> Result<Vec<AudiobookProgress>, StorageError> {
        let limit = i64::try_from(limit.clamp(1, 5000)).unwrap_or(500);
        let rows = sqlx::query(
            "SELECT user_id, item_id, current_time_secs, duration_secs, progress, is_finished, last_update_ms FROM audiobook_progress WHERE user_id = ? ORDER BY last_update_ms DESC, item_id ASC LIMIT ?",
        )
        .bind(user_id)
        .bind(limit)
        .fetch_all(self.pools.read())
        .await?;
        rows.iter().map(audiobook_progress_from_row).collect()
    }

    /// 列出用户最近更新的、位于已启用有声书根目录内 `Audiobook` 条目的至多 `limit` 条进度
    /// （`last_update_ms` 倒序，`item_id` 升序）。
    ///
    /// 用于 `/login`、`/authorize`、`/api/me` 与 `/personalized` 响应内嵌的进度摘要：
    /// 可见性谓词（条目类型、根目录启用与种类）全部在 `ORDER BY ... LIMIT` 之前下推到 SQL，
    /// 因此禁用根目录或非有声书条目上的海量新近进度不会挤占限额、截掉更早的可见进度。
    pub async fn list_recent_visible_for_user(
        &self,
        user_id: i64,
        limit: usize,
    ) -> Result<Vec<AudiobookProgress>, StorageError> {
        let limit = i64::try_from(limit.clamp(1, 5000)).unwrap_or(500);
        let rows = sqlx::query(
            "SELECT p.user_id, p.item_id, p.current_time_secs, p.duration_secs, p.progress, p.is_finished, p.last_update_ms \
             FROM audiobook_progress p \
             JOIN library_items i ON i.id = p.item_id \
             JOIN library_roots r ON r.id = i.root_id \
             WHERE p.user_id = ? \
               AND i.missing_since IS NULL \
               AND i.item_type = 'Audiobook' \
               AND r.enabled = 1 \
               AND r.kind = 'audiobooks' \
             ORDER BY p.last_update_ms DESC, p.item_id ASC \
             LIMIT ?",
        )
        .bind(user_id)
        .bind(limit)
        .fetch_all(self.pools.read())
        .await?;
        rows.iter().map(audiobook_progress_from_row).collect()
    }

    /// 列出用户处于「继续收听」状态的至多 `limit` 条有声书进度及其条目，按
    /// `last_update_ms` 倒序、`item_id` 升序。
    ///
    /// 「继续收听」= 未完成且已播放超过 0 秒，并且条目是位于已启用有声书根目录内的
    /// `Audiobook`。`root_id` 为 `Some` 时仅返回该根目录内的条目。所有过滤谓词都在
    /// `ORDER BY ... LIMIT` 之前下推到 SQL：已听完或其它根目录/类型的新近进度行不会
    /// 挤占限额，从而不会把更早的未完成有声书从结果里截掉。
    pub async fn list_in_progress_for_user(
        &self,
        user_id: i64,
        root_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<(AudiobookProgress, LibraryItem)>, StorageError> {
        let limit = limit.clamp(1, 5000);
        let rows = sqlx::query(
            "SELECT p.user_id, p.item_id, p.current_time_secs, p.duration_secs, p.progress, p.is_finished, p.last_update_ms, i.* \
             FROM audiobook_progress p \
             JOIN library_items i ON i.id = p.item_id \
             JOIN library_roots r ON r.id = i.root_id \
             WHERE p.user_id = ? \
               AND p.is_finished = 0 \
               AND p.current_time_secs > 0 \
               AND i.missing_since IS NULL \
               AND i.item_type = 'Audiobook' \
               AND r.enabled = 1 \
               AND r.kind = 'audiobooks' \
               AND (? IS NULL OR i.root_id = ?) \
             ORDER BY p.last_update_ms DESC, p.item_id ASC \
             LIMIT ?",
        )
        .bind(user_id)
        .bind(root_id)
        .bind(root_id)
        .bind(limit)
        .fetch_all(self.pools.read())
        .await?;
        rows.iter()
            .map(|row| Ok((audiobook_progress_from_row(row)?, item_from_row(row)?)))
            .collect()
    }

    /// 写入或覆盖进度；负值归零、`progress` 钳制到 0.0–1.0。
    pub async fn upsert(
        &self,
        progress: &AudiobookProgress,
    ) -> Result<AudiobookProgress, StorageError> {
        let current_time_secs = if progress.current_time_secs.is_finite() {
            progress.current_time_secs.max(0.0)
        } else {
            0.0
        };
        let duration_secs = if progress.duration_secs.is_finite() {
            progress.duration_secs.max(0.0)
        } else {
            0.0
        };
        let ratio = if progress.progress.is_finite() {
            progress.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        sqlx::query(
            "INSERT INTO audiobook_progress (user_id, item_id, current_time_secs, duration_secs, progress, is_finished, last_update_ms) VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET current_time_secs = excluded.current_time_secs, duration_secs = excluded.duration_secs, progress = excluded.progress, is_finished = excluded.is_finished, last_update_ms = excluded.last_update_ms",
        )
        .bind(progress.user_id)
        .bind(progress.item_id)
        .bind(current_time_secs)
        .bind(duration_secs)
        .bind(ratio)
        .bind(progress.is_finished)
        .bind(progress.last_update_ms.max(0))
        .execute(self.pools.write())
        .await?;
        self.get(progress.user_id, progress.item_id)
            .await?
            .ok_or_else(|| StorageError::NotFound("audiobook progress".to_owned()))
    }

    /// 删除用户对指定有声书的进度；返回是否确有删除。
    pub async fn delete(&self, user_id: i64, item_id: i64) -> Result<bool, StorageError> {
        let result =
            sqlx::query("DELETE FROM audiobook_progress WHERE user_id = ? AND item_id = ?")
                .bind(user_id)
                .bind(item_id)
                .execute(self.pools.write())
                .await?;
        Ok(result.rows_affected() > 0)
    }
}

fn audiobook_progress_from_row(row: &SqliteRow) -> Result<AudiobookProgress, StorageError> {
    Ok(AudiobookProgress {
        user_id: row.try_get("user_id")?,
        item_id: row.try_get("item_id")?,
        current_time_secs: row.try_get("current_time_secs")?,
        duration_secs: row.try_get("duration_secs")?,
        progress: row.try_get("progress")?,
        is_finished: row.try_get("is_finished")?,
        last_update_ms: row.try_get("last_update_ms")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_database;
    use crate::user::{NewUser, UserRepo};
    use crate::vault::CredentialVault;

    #[tokio::test]
    async fn emby_session_stores_only_hash_and_honors_version_and_active_flags() {
        let (database, _dir) = test_database("emby-session").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let user = users
            .create(&NewUser {
                name: "alice".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user");
        let sessions = EmbySessionRepo::new(database.pool().clone());
        let new_session = NewEmbySession {
            user_id: user.id,
            token_version: user.token_version,
            client_name: Some("client".to_owned()),
            device_id: Some("device".to_owned()),
            device_name: Some("name".to_owned()),
            ttl_secs: 60,
        };
        let issued = sessions.issue(&new_session).await.expect("issue");
        assert!(issued.token.len() >= 40);
        assert_ne!(issued.token, issued.session.token_hash);
        assert_eq!(issued.session.token_hash.len(), 64);
        let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM emby_sessions")
            .fetch_all(database.pool())
            .await
            .expect("stored rows");
        assert_eq!(stored, vec![issued.session.token_hash.clone()]);
        let plaintext_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM emby_sessions WHERE token_hash = ?")
                .bind(&issued.token)
                .fetch_one(database.pool())
                .await
                .expect("plaintext count");
        assert_eq!(plaintext_rows, 0);
        assert!(
            !stored
                .iter()
                .any(|hash| hash.contains(issued.token.as_str()))
        );

        let authenticated = sessions
            .authenticate(&issued.token)
            .await
            .expect("authenticate")
            .expect("session valid");
        assert_eq!(authenticated.user.id, user.id);
        assert_eq!(authenticated.user.name, "alice");
        assert!(
            sessions
                .authenticate("not-a-real-token")
                .await
                .expect("authenticate")
                .is_none()
        );

        // token_version 递增（改密/登出）立即失效。
        assert!(users.bump_token_version(user.id).await.expect("bump"));
        assert!(
            sessions
                .authenticate(&issued.token)
                .await
                .expect("authenticate")
                .is_none()
        );

        // 以新版本重新签发；停用立即失效。
        let user = users
            .get_by_id(user.id)
            .await
            .expect("get user")
            .expect("user exists");
        let issued = sessions
            .issue(&NewEmbySession {
                token_version: user.token_version,
                ..new_session.clone()
            })
            .await
            .expect("issue again");
        assert!(
            sessions
                .authenticate(&issued.token)
                .await
                .expect("authenticate")
                .is_some()
        );
        sqlx::query("UPDATE users SET is_active = 0 WHERE id = ?")
            .bind(user.id)
            .execute(database.pool())
            .await
            .expect("deactivate");
        assert!(
            sessions
                .authenticate(&issued.token)
                .await
                .expect("authenticate")
                .is_none()
        );
        sqlx::query("UPDATE users SET is_active = 1 WHERE id = ?")
            .bind(user.id)
            .execute(database.pool())
            .await
            .expect("reactivate");

        // 撤销与过期。
        assert!(sessions.revoke(&issued.token).await.expect("revoke"));
        assert!(
            sessions
                .authenticate(&issued.token)
                .await
                .expect("authenticate")
                .is_none()
        );
        let expired = sessions
            .issue(&NewEmbySession {
                ttl_secs: 1,
                ..new_session
            })
            .await
            .expect("issue expiring");
        sqlx::query("UPDATE emby_sessions SET expires_at = 1 WHERE id = ?")
            .bind(expired.session.id)
            .execute(database.pool())
            .await
            .expect("expire");
        assert!(
            sessions
                .authenticate(&expired.token)
                .await
                .expect("authenticate")
                .is_none()
        );
    }
    #[tokio::test]
    async fn emby_session_prune_expired_and_trim_user_sessions_keep_newest() {
        let (database, _dir) = test_database("emby-session-trim").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let alice = users
            .create(&NewUser {
                name: "alice-trim".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("alice");
        let sessions = EmbySessionRepo::new(database.pool().clone());
        let expired = sessions
            .issue(&NewEmbySession {
                user_id: alice.id,
                token_version: alice.token_version,
                client_name: Some("client".to_owned()),
                device_id: Some("device".to_owned()),
                device_name: Some("name".to_owned()),
                ttl_secs: 60,
            })
            .await
            .expect("issue expired");
        sqlx::query("UPDATE emby_sessions SET expires_at = 1 WHERE id = ?")
            .bind(expired.session.id)
            .execute(database.pool())
            .await
            .expect("expire");
        let live = sessions
            .issue(&NewEmbySession {
                user_id: alice.id,
                token_version: alice.token_version,
                client_name: Some("client".to_owned()),
                device_id: Some("device".to_owned()),
                device_name: Some("name".to_owned()),
                ttl_secs: 600,
            })
            .await
            .expect("issue live");
        assert_eq!(sessions.prune_expired().await.expect("prune"), 1);
        assert!(
            sessions
                .authenticate(&expired.token)
                .await
                .expect("auth")
                .is_none()
        );
        assert!(
            sessions
                .authenticate(&live.token)
                .await
                .expect("auth")
                .is_some()
        );

        let bob = users
            .create(&NewUser {
                name: "bob-trim".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("bob");
        let mut tokens = Vec::new();
        for _ in 0..35 {
            let issued = sessions
                .issue(&NewEmbySession {
                    user_id: bob.id,
                    token_version: bob.token_version,
                    client_name: Some("client".to_owned()),
                    device_id: Some("device".to_owned()),
                    device_name: Some("name".to_owned()),
                    ttl_secs: 600,
                })
                .await
                .expect("issue bob");
            tokens.push(issued.token);
        }
        assert_eq!(
            sessions.trim_user_sessions(bob.id, 32).await.expect("trim"),
            3
        );
        for token in &tokens[..3] {
            assert!(sessions.authenticate(token).await.expect("auth").is_none());
        }
        for token in &tokens[3..] {
            assert!(sessions.authenticate(token).await.expect("auth").is_some());
        }
        assert!(
            sessions
                .authenticate(&live.token)
                .await
                .expect("auth")
                .is_some()
        );
    }

    async fn test_root(library: &LibraryRepo, label: &str) -> LibraryRoot {
        library
            .create_root(&NewLibraryRoot {
                name: label.to_owned(),
                kind: LibraryRootKind::Movies,
                path: format!("/library/{label}"),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root")
    }

    #[tokio::test]
    async fn upsert_preserves_admin_locked_markers_and_item_id_across_rescans() {
        let (database, _dir) = test_database("markers-locked").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "markers").await;
        let mut draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Movie",
            "/library/markers/movie.mkv",
        );
        draft.file_size = Some(10);
        draft.file_mtime = Some(100);
        let first = library.upsert_item(&draft).await.expect("first upsert");
        assert!(!first.markers_locked);
        let custom = Markers {
            intro_start_ms: Some(1_000),
            intro_end_ms: Some(2_000),
            credits_start_ms: Some(3_000),
        };
        let updated = library
            .update_markers(first.id, &custom)
            .await
            .expect("update markers")
            .expect("item exists");
        assert!(updated.markers_locked);
        assert_eq!(updated.markers, custom);

        // 模拟重扫：文件大小/修改时间变化，且扫描器给出不同的自动标记。
        draft.file_size = Some(20);
        draft.file_mtime = Some(200);
        draft.markers = Markers {
            intro_start_ms: Some(9_000),
            intro_end_ms: None,
            credits_start_ms: Some(8_000),
        };
        let rescanned = library.upsert_item(&draft).await.expect("rescan upsert");
        assert_eq!(rescanned.id, first.id, "same row must be updated");
        assert_eq!(
            rescanned.markers, custom,
            "locked markers must be preserved"
        );
        assert!(rescanned.markers_locked);
        assert_eq!(rescanned.file_size, Some(20), "other fields still update");
        assert!(rescanned.updated_at > updated.updated_at);

        // 管理员显式清空标记同样保持锁定，重扫不得重新注入自动标记。
        let cleared = library
            .update_markers(first.id, &Markers::default())
            .await
            .expect("clear markers")
            .expect("item exists");
        assert_eq!(cleared.markers, Markers::default());
        let after_clear = library
            .upsert_item(&draft)
            .await
            .expect("rescan after clear");
        assert_eq!(after_clear.markers, Markers::default());
        assert!(after_clear.markers_locked);
    }

    #[tokio::test]
    async fn concurrent_upserts_on_same_path_are_atomic_and_produce_one_row() {
        let (database, _dir) = test_database("concurrent-upsert").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "concurrent").await;
        let mut handles = Vec::new();
        for index in 0..8_i64 {
            let library = library.clone();
            let root_id = root.id;
            handles.push(tokio::spawn(async move {
                let mut draft = NewLibraryItem::new(
                    root_id,
                    LibraryItemType::Movie,
                    format!("Movie {index}"),
                    "/library/concurrent/same.mkv",
                );
                draft.file_size = Some(index);
                library.upsert_item(&draft).await.map(|item| item.id)
            }));
        }
        let mut ids = std::collections::HashSet::new();
        for handle in handles {
            ids.insert(handle.await.expect("join").expect("concurrent upsert"));
        }
        assert_eq!(
            ids.len(),
            1,
            "all concurrent upserts must resolve to one row"
        );
        let items = library
            .list_items(&LibraryItemFilter {
                root_ids: Some(vec![root.id]),
                ..LibraryItemFilter::default()
            })
            .await
            .expect("list");
        assert_eq!(items.len(), 1);
    }

    #[tokio::test]
    async fn update_root_rejects_kind_or_path_change_when_items_exist() {
        let (database, _dir) = test_database("root-change-guard").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "guard").await;
        let draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Movie",
            "/library/guard/movie.mkv",
        );
        library.upsert_item(&draft).await.expect("item");

        let kind_change = LibraryRootPatch {
            kind: Some(LibraryRootKind::TvShows),
            ..LibraryRootPatch::default()
        };
        assert!(matches!(
            library.update_root(root.id, &kind_change).await,
            Err(StorageError::Conflict(_))
        ));
        let path_change = LibraryRootPatch {
            path: Some("/library/moved".to_owned()),
            ..LibraryRootPatch::default()
        };
        assert!(matches!(
            library.update_root(root.id, &path_change).await,
            Err(StorageError::Conflict(_))
        ));
        let rename = LibraryRootPatch {
            name: Some("Renamed".to_owned()),
            ..LibraryRootPatch::default()
        };
        let renamed = library.update_root(root.id, &rename).await.expect("rename");
        assert_eq!(renamed.name, "Renamed");
    }

    #[tokio::test]
    async fn recursive_cte_and_chunked_lookups_survive_above_1100_descendants() {
        let (database, _dir) = test_database("many-descendants").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "many-descendants").await;
        let series = library
            .upsert_item(&NewLibraryItem::new(
                root.id,
                LibraryItemType::Series,
                "Show",
                "/library/many-descendants/Show",
            ))
            .await
            .expect("series");
        let mut season = NewLibraryItem::new(
            root.id,
            LibraryItemType::Season,
            "Season 1",
            "/library/many-descendants/Show/Season 1",
        );
        season.parent_id = Some(series.id);
        season.season_number = Some(1);
        let season = library.upsert_item(&season).await.expect("season");
        let mut episode_ids = Vec::new();
        for index in 0..1_200_i64 {
            let mut draft = NewLibraryItem::new(
                root.id,
                LibraryItemType::Episode,
                format!("Episode {index}"),
                format!("/library/many-descendants/Show/Season 1/E{index}.mkv"),
            );
            draft.parent_id = Some(season.id);
            draft.season_number = Some(1);
            draft.episode_number = Some(index);
            episode_ids.push(
                library
                    .upsert_item(&draft)
                    .await
                    .expect("episode upsert")
                    .id,
            );
        }

        let filter = LibraryItemFilter {
            root_ids: Some(vec![root.id]),
            parent_id: Some(series.id),
            recursive: true,
            item_types: vec![LibraryItemType::Episode],
            ..LibraryItemFilter::default()
        };
        assert_eq!(library.count_items(&filter).await.expect("count"), 1_200);
        let listed = library.list_items(&filter).await.expect("list");
        assert_eq!(listed.len(), 1_200);
        assert!(
            listed
                .iter()
                .all(|item| item.item_type == LibraryItemType::Episode)
        );

        let mut lookup_ids = episode_ids.clone();
        lookup_ids.extend([series.id, season.id]);
        let fetched = library
            .get_items_by_ids(&lookup_ids)
            .await
            .expect("chunked batch lookup");
        assert_eq!(fetched.len(), 1_202, "all chunks must be fetched");
        assert!(fetched.iter().any(|item| item.id == series.id));
        assert!(fetched.iter().any(|item| item.id == season.id));

        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let user = users
            .create(&NewUser {
                name: "alice".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user");
        let play_states = PlayStateRepo::new(database.pool().clone());
        play_states
            .set_played(user.id, episode_ids[0], true)
            .await
            .expect("play state");
        let states = play_states
            .list_for_items(user.id, &episode_ids)
            .await
            .expect("chunked play state lookup");
        assert_eq!(states.len(), 1);
        assert!(
            states
                .get(&episode_ids[0])
                .is_some_and(|state| state.played)
        );
    }

    #[tokio::test]
    async fn update_root_guard_is_atomic_and_leaves_row_unchanged_on_conflict() {
        let (database, _dir) = test_database("root-change-atomic").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "atomic-guard").await;
        let draft = NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Movie",
            "/library/atomic-guard/movie.mkv",
        );
        library.upsert_item(&draft).await.expect("item");
        let kind_change = LibraryRootPatch {
            kind: Some(LibraryRootKind::TvShows),
            path: Some("/library/atomic-guard-moved".to_owned()),
            name: Some("Should Not Apply".to_owned()),
            ..LibraryRootPatch::default()
        };
        assert!(matches!(
            library.update_root(root.id, &kind_change).await,
            Err(StorageError::Conflict(_))
        ));
        let after = library.get_root(root.id).await.expect("get").expect("root");
        assert_eq!(after.kind, LibraryRootKind::Movies);
        assert_eq!(after.path, "/library/atomic-guard");
        assert_eq!(after.name, "atomic-guard");
        // Removing all items makes the same change succeed atomically.
        let items = library
            .list_items(&LibraryItemFilter {
                root_ids: Some(vec![root.id]),
                ..LibraryItemFilter::default()
            })
            .await
            .expect("list");
        for item in items {
            library.delete_item(item.id).await.expect("delete item");
        }
        let changed = library
            .update_root(root.id, &kind_change)
            .await
            .expect("update");
        assert_eq!(changed.kind, LibraryRootKind::TvShows);
        assert_eq!(changed.path, "/library/atomic-guard-moved");
        assert_eq!(changed.name, "Should Not Apply");
    }

    #[tokio::test]
    async fn emby_sessions_expires_at_index_exists() {
        let (database, _dir) = test_database("emby-index").await;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_emby_sessions_expires_at'",
        )
        .fetch_one(database.pool())
        .await
        .expect("query sqlite_master");
        assert_eq!(count, 1);
    }
    async fn phase8b_user(users: &UserRepo, name: &str) -> crate::user::User {
        users
            .create(&NewUser {
                name: name.to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user")
    }

    #[tokio::test]
    async fn phase8b_subsonic_credentials_encrypt_aad_and_revoke() {
        let (database, _dir) = test_database("phase8b-subsonic-cred").await;
        let vault = CredentialVault::generate().expect("vault");
        let users = UserRepo::new(database.pool().clone(), vault.clone());
        let alice = phase8b_user(&users, "alice-subsonic").await;
        let bob = phase8b_user(&users, "bob-subsonic").await;
        let repo = SubsonicCredentialRepo::new(database.pool().clone(), vault);
        let api_hash = "a".repeat(64);
        let credential = repo
            .upsert(alice.id, &api_hash, "isolated-app-password-123456")
            .await
            .expect("upsert");
        assert_eq!(credential.user_id, alice.id);
        assert_eq!(credential.api_key_hash, api_hash);
        assert_eq!(
            repo.find_user_id_by_api_key_hash(&api_hash)
                .await
                .expect("find"),
            Some(alice.id)
        );
        assert_eq!(
            repo.get_decrypted_app_password(alice.id)
                .await
                .expect("decrypt"),
            Some("isolated-app-password-123456".to_owned())
        );
        let stored: String = sqlx::query_scalar(
            "SELECT app_password_enc FROM subsonic_credentials WHERE user_id = ?",
        )
        .bind(alice.id)
        .fetch_one(database.pool())
        .await
        .expect("ciphertext");
        assert!(!stored.contains("isolated-app-password"));
        // AAD 绑定 user_id：把 alice 的密文挪给 bob 必须解密失败。
        sqlx::query(
            "INSERT INTO subsonic_credentials (user_id, api_key_hash, app_password_enc, created_at, updated_at) VALUES (?, ?, ?, 1, 1)",
        )
        .bind(bob.id)
        .bind("b".repeat(64))
        .bind(&stored)
        .execute(database.pool())
        .await
        .expect("copy ciphertext");
        assert!(
            repo.get_decrypted_app_password(bob.id).await.is_err(),
            "ciphertext must be bound to the owning user id"
        );
        // 轮换保留 created_at 并更新摘要。
        let rotated = repo
            .upsert(alice.id, &"c".repeat(64), "new-isolated-app-password")
            .await
            .expect("rotate");
        assert_eq!(rotated.created_at, credential.created_at);
        assert_eq!(
            repo.find_user_id_by_api_key_hash(&api_hash)
                .await
                .expect("old key revoked"),
            None
        );
        assert!(repo.delete(alice.id).await.expect("delete"));
        assert!(repo.get(alice.id).await.expect("get").is_none());
        assert!(!repo.delete(alice.id).await.expect("delete missing"));
    }

    #[tokio::test]
    async fn phase8b_subsonic_stars_are_user_scoped() {
        let (database, _dir) = test_database("phase8b-stars").await;
        let vault = CredentialVault::generate().expect("vault");
        let users = UserRepo::new(database.pool().clone(), vault);
        let alice = phase8b_user(&users, "alice-stars").await;
        let bob = phase8b_user(&users, "bob-stars").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = library
            .create_root(&NewLibraryRoot {
                name: "music".to_owned(),
                kind: LibraryRootKind::Music,
                path: "/library/stars".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root");
        let item = library
            .upsert_item(&NewLibraryItem::new(
                root.id,
                LibraryItemType::Audio,
                "Track",
                "/library/stars/track.flac",
            ))
            .await
            .expect("item");
        let stars = SubsonicStarRepo::new(database.pool().clone());
        stars.star(alice.id, item.id).await.expect("star");
        assert!(stars.is_starred(alice.id, item.id).await.expect("check"));
        assert!(!stars.is_starred(bob.id, item.id).await.expect("check"));
        assert_eq!(
            stars.list_for_user(alice.id).await.expect("list"),
            vec![item.id]
        );
        assert!(stars.list_for_user(bob.id).await.expect("list").is_empty());
        assert!(!stars.unstar(bob.id, item.id).await.expect("unstar"));
        assert!(stars.unstar(alice.id, item.id).await.expect("unstar"));
        assert!(
            stars
                .list_for_user(alice.id)
                .await
                .expect("list")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn phase8b_abs_sessions_honor_version_revoke_and_trim() {
        let (database, _dir) = test_database("phase8b-abs").await;
        let vault = CredentialVault::generate().expect("vault");
        let users = UserRepo::new(database.pool().clone(), vault);
        let alice = phase8b_user(&users, "alice-abs").await;
        let sessions = AbsSessionRepo::new(database.pool().clone());
        let issued = sessions
            .issue(&NewAbsSession {
                user_id: alice.id,
                token_version: alice.token_version,
                ttl_secs: 600,
            })
            .await
            .expect("issue");
        assert_eq!(issued.session.token_hash.len(), 64);
        let stored: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM abs_sessions")
            .fetch_all(database.pool())
            .await
            .expect("rows");
        assert_eq!(stored, vec![issued.session.token_hash.clone()]);
        assert!(!stored[0].contains(&issued.token));
        let authenticated = sessions
            .authenticate(&issued.token)
            .await
            .expect("auth")
            .expect("valid");
        assert_eq!(authenticated.user.id, alice.id);
        // 主用户 token_version 递增后旧会话立即失效。
        assert!(users.bump_token_version(alice.id).await.expect("bump"));
        assert!(
            sessions
                .authenticate(&issued.token)
                .await
                .expect("auth")
                .is_none()
        );
        let reissued = sessions
            .issue(&NewAbsSession {
                user_id: alice.id,
                token_version: alice.token_version + 1,
                ttl_secs: 600,
            })
            .await
            .expect("issue2");
        assert!(sessions.revoke(&reissued.token).await.expect("revoke"));
        assert!(
            sessions
                .authenticate(&reissued.token)
                .await
                .expect("auth")
                .is_none()
        );
        for _ in 0..35 {
            sessions
                .issue(&NewAbsSession {
                    user_id: alice.id,
                    token_version: alice.token_version + 1,
                    ttl_secs: 600,
                })
                .await
                .expect("issue many");
        }
        assert!(
            sessions
                .trim_user_sessions(alice.id, 32)
                .await
                .expect("trim")
                >= 1
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM abs_sessions WHERE user_id = ?")
            .bind(alice.id)
            .fetch_one(database.pool())
            .await
            .expect("count");
        assert_eq!(count, 32);
    }

    #[tokio::test]
    async fn phase8b_audiobook_progress_is_scoped_and_clamped() {
        let (database, _dir) = test_database("phase8b-progress").await;
        let vault = CredentialVault::generate().expect("vault");
        let users = UserRepo::new(database.pool().clone(), vault);
        let alice = phase8b_user(&users, "alice-progress").await;
        let bob = phase8b_user(&users, "bob-progress").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = library
            .create_root(&NewLibraryRoot {
                name: "books".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/books".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root");
        let item = library
            .upsert_item(&NewLibraryItem::new(
                root.id,
                LibraryItemType::Audiobook,
                "Book",
                "/library/books/book.m4b",
            ))
            .await
            .expect("item");
        assert_eq!(
            library
                .item_counts(Some(&[root.id]))
                .await
                .expect("counts")
                .audiobooks,
            1
        );
        let progress = AudiobookProgressRepo::new(database.pool().clone());
        let saved = progress
            .upsert(&AudiobookProgress {
                user_id: alice.id,
                item_id: item.id,
                current_time_secs: 12.5,
                duration_secs: 100.0,
                progress: 1.5,
                is_finished: false,
                last_update_ms: 1_000,
            })
            .await
            .expect("upsert");
        assert!((saved.progress - 1.0).abs() < f64::EPSILON);
        assert_eq!(
            progress
                .get(alice.id, item.id)
                .await
                .expect("get")
                .expect("row")
                .current_time_secs,
            12.5
        );
        assert!(progress.get(bob.id, item.id).await.expect("get").is_none());
        assert!(
            progress
                .list_for_user(bob.id)
                .await
                .expect("list")
                .is_empty()
        );
        assert!(!progress.delete(bob.id, item.id).await.expect("delete"));
        assert!(!progress.delete(bob.id, item.id).await.expect("delete"));
        assert!(progress.delete(alice.id, item.id).await.expect("delete"));
        assert!(
            progress
                .get(alice.id, item.id)
                .await
                .expect("get")
                .is_none()
        );
    }

    #[tokio::test]
    async fn batch_children_group_chunk_and_sort_by_season_episode_id() {
        let (database, _dir) = test_database("batch-children").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "batch-children").await;
        let mut parents = Vec::new();
        for index in 0..3 {
            let book = library
                .upsert_item(&NewLibraryItem::new(
                    root.id,
                    LibraryItemType::Audiobook,
                    format!("Book {index}"),
                    format!("/library/batch-children/book-{index}.m4b"),
                ))
                .await
                .expect("book");
            parents.push(book);
        }
        // 两个子条目故意使用相同 season/episode，验证组内按 (season, episode, id) 稳定排序。
        for (index, book) in parents.iter().enumerate() {
            for child_index in 0..2 {
                let mut draft = NewLibraryItem::new(
                    root.id,
                    LibraryItemType::Audio,
                    format!("Track {index}-{child_index}"),
                    format!("/library/batch-children/book-{index}/track-{child_index}.mp3"),
                );
                draft.parent_id = Some(book.id);
                draft.season_number = Some(1);
                draft.episode_number = Some(1);
                library.upsert_item(&draft).await.expect("child");
            }
        }
        // 501 个父 ID（其中 498 个不存在）迫使实现按 500 分块，且不触发 SQLite 变量上限。
        let mut query_ids: Vec<i64> = parents.iter().map(|parent| parent.id).collect();
        query_ids.extend((0..498).map(|offset| 1_000_000 + offset));
        assert_eq!(query_ids.len(), 501);
        let grouped = library
            .list_children_by_parent_ids(&query_ids)
            .await
            .expect("batch children");
        assert_eq!(grouped.len(), 3);
        for parent in &parents {
            let children = grouped.get(&parent.id).expect("parent group");
            assert_eq!(children.len(), 2);
            assert!(
                children
                    .iter()
                    .all(|child| child.parent_id == Some(parent.id))
            );
            assert!(children.windows(2).all(|pair| pair[0].id < pair[1].id));
        }
        assert!(
            library
                .list_children_by_parent_ids(&[])
                .await
                .expect("empty")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn search_filter_escapes_like_wildcards_matches_metadata_and_honors_limit() {
        let (database, _dir) = test_database("search-escape").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "search-escape").await;
        for (title, artist, narrator) in [
            ("Alpha 100%", None, None),
            ("Alpha 200", None, None),
            ("Beta_One", None, None),
            ("Gamma", Some("Dune Author"), None),
            ("Delta", None, Some("Great Narrator")),
        ] {
            let mut draft = NewLibraryItem::new(
                root.id,
                LibraryItemType::Audiobook,
                title,
                format!("/library/search-escape/{}.m4b", title.replace(' ', "-")),
            );
            draft.artist = artist.map(str::to_owned);
            draft.narrator = narrator.map(str::to_owned);
            library.upsert_item(&draft).await.expect("item");
        }
        let search = |needle: &str| LibraryItemFilter {
            root_ids: Some(vec![root.id]),
            search: Some(needle.to_owned()),
            ..LibraryItemFilter::default()
        };
        let percent = library.list_items(&search("%")).await.expect("percent");
        assert_eq!(percent.len(), 1);
        assert_eq!(percent[0].title, "Alpha 100%");
        let underscore = library.list_items(&search("_")).await.expect("underscore");
        assert_eq!(underscore.len(), 1);
        assert_eq!(underscore[0].title, "Beta_One");
        let artist = library
            .list_items(&search("dune author"))
            .await
            .expect("artist");
        assert_eq!(artist.len(), 1);
        assert_eq!(artist[0].title, "Gamma");
        let narrator = library
            .list_items(&search("great narrator"))
            .await
            .expect("narrator");
        assert_eq!(narrator.len(), 1);
        assert_eq!(narrator[0].title, "Delta");
        let alpha = library.list_items(&search("alpha")).await.expect("alpha");
        assert_eq!(alpha.len(), 2);
        let mut limited = search("alpha");
        limited.limit = Some(1);
        assert_eq!(
            library.list_items(&limited).await.expect("limited").len(),
            1
        );
    }

    #[tokio::test]
    async fn progress_list_recent_for_user_caps_at_limit_most_recent_first() {
        let (database, _dir) = test_database("progress-recent-cap").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let alice = phase8b_user(&users, "alice-recent").await;
        let library = LibraryRepo::new(database.pool().clone());
        let root = library
            .create_root(&NewLibraryRoot {
                name: "books".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/progress-recent".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root");
        let progress = AudiobookProgressRepo::new(database.pool().clone());
        let total: i64 = 505;
        for index in 0..total {
            let item = library
                .upsert_item(&NewLibraryItem::new(
                    root.id,
                    LibraryItemType::Audiobook,
                    format!("Book {index}"),
                    format!("/library/progress-recent/book-{index}.m4b"),
                ))
                .await
                .expect("item");
            progress
                .upsert(&AudiobookProgress {
                    user_id: alice.id,
                    item_id: item.id,
                    current_time_secs: 1.0,
                    duration_secs: 10.0,
                    progress: 0.1,
                    is_finished: false,
                    last_update_ms: 1_000 + index,
                })
                .await
                .expect("progress");
        }
        let recent = progress
            .list_recent_for_user(alice.id, 500)
            .await
            .expect("recent");
        assert_eq!(recent.len(), 500);
        assert_eq!(recent[0].last_update_ms, 1_000 + total - 1);
        assert_eq!(recent[499].last_update_ms, 1_000 + total - 500);
        assert!(
            recent
                .windows(2)
                .all(|pair| pair[0].last_update_ms >= pair[1].last_update_ms)
        );
        let small = progress
            .list_recent_for_user(alice.id, 10)
            .await
            .expect("small");
        assert_eq!(small.len(), 10);
        assert_eq!(
            progress.list_for_user(alice.id).await.expect("all").len(),
            usize::try_from(total).expect("total")
        );
    }

    async fn seed_progress_item(
        library: &LibraryRepo,
        progress: &AudiobookProgressRepo,
        user_id: i64,
        root_id: i64,
        item_type: LibraryItemType,
        title: &str,
        state: (f64, bool, i64),
    ) -> i64 {
        let (current_time_secs, is_finished, last_update_ms) = state;
        let item = library
            .upsert_item(&NewLibraryItem::new(
                root_id,
                item_type,
                title,
                format!("/library/{root_id}/{title}.m4b"),
            ))
            .await
            .expect("seed item");
        progress
            .upsert(&AudiobookProgress {
                user_id,
                item_id: item.id,
                current_time_secs,
                duration_secs: 600.0,
                progress: if is_finished { 1.0 } else { 0.1 },
                is_finished,
                last_update_ms,
            })
            .await
            .expect("seed progress");
        item.id
    }

    #[tokio::test]
    async fn progress_list_in_progress_for_user_filters_before_limit_and_scopes_root() {
        let (database, _dir) = test_database("progress-in-progress-filter").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let alice = phase8b_user(&users, "alice-in-progress").await;
        let library = LibraryRepo::new(database.pool().clone());
        let progress = AudiobookProgressRepo::new(database.pool().clone());
        let root_a = library
            .create_root(&NewLibraryRoot {
                name: "books-a".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/progress-in-progress-a".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root a");
        let root_b = library
            .create_root(&NewLibraryRoot {
                name: "books-b".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/progress-in-progress-b".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root b");
        let disabled_root = library
            .create_root(&NewLibraryRoot {
                name: "books-disabled".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/progress-in-progress-disabled".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: false,
            })
            .await
            .expect("disabled root");

        // 回归 1：1 本较旧的未完成有声书 + 510 本更新的已听完有声书（同一库）。
        let old_id = seed_progress_item(
            &library,
            &progress,
            alice.id,
            root_a.id,
            LibraryItemType::Audiobook,
            "Old Unfinished",
            (5.0, false, 1_000),
        )
        .await;
        let tie_id = seed_progress_item(
            &library,
            &progress,
            alice.id,
            root_a.id,
            LibraryItemType::Audiobook,
            "Tie Unfinished",
            (6.0, false, 1_000),
        )
        .await;
        for index in 0..510 {
            seed_progress_item(
                &library,
                &progress,
                alice.id,
                root_a.id,
                LibraryItemType::Audiobook,
                &format!("Finished {index}"),
                (600.0, true, 10_000 + index),
            )
            .await;
        }
        // 更新的干扰行：非有声书类型、零播放位置、禁用根目录，全部必须被 SQL 过滤。
        let audio_id = seed_progress_item(
            &library,
            &progress,
            alice.id,
            root_a.id,
            LibraryItemType::Audio,
            "Audio Child",
            (7.0, false, 500_000),
        )
        .await;
        let zero_id = seed_progress_item(
            &library,
            &progress,
            alice.id,
            root_a.id,
            LibraryItemType::Audiobook,
            "Zero Position",
            (0.0, false, 600_000),
        )
        .await;
        let disabled_id = seed_progress_item(
            &library,
            &progress,
            alice.id,
            disabled_root.id,
            LibraryItemType::Audiobook,
            "Disabled Root Book",
            (8.0, false, 700_000),
        )
        .await;

        let scoped_a = progress
            .list_in_progress_for_user(alice.id, Some(root_a.id), 50)
            .await
            .expect("scoped a");
        let scoped_a_ids: Vec<i64> = scoped_a.iter().map(|(row, _)| row.item_id).collect();
        assert_eq!(
            scoped_a_ids,
            vec![old_id, tie_id],
            "unfinished audiobooks in root A must survive 510 newer finished rows; ties order by item_id ASC"
        );
        assert_eq!(scoped_a[0].1.id, old_id);
        assert_eq!(scoped_a[0].1.title, "Old Unfinished");
        assert_eq!(scoped_a[0].0.current_time_secs, 5.0);
        assert!(
            scoped_a.iter().all(|(_, item)| item.root_id == root_a.id
                && item.item_type == LibraryItemType::Audiobook)
        );
        for hidden_id in [audio_id, zero_id, disabled_id] {
            assert!(!scoped_a_ids.contains(&hidden_id));
        }

        let global_before_b = progress
            .list_in_progress_for_user(alice.id, None, 50)
            .await
            .expect("global before b");
        assert_eq!(
            global_before_b
                .iter()
                .map(|(row, _)| row.item_id)
                .collect::<Vec<_>>(),
            vec![old_id, tie_id]
        );

        // 回归 2：510 本更新的未完成有声书都在 Library B，限定 Library A 仍返回 A 的书。
        for index in 0..510 {
            seed_progress_item(
                &library,
                &progress,
                alice.id,
                root_b.id,
                LibraryItemType::Audiobook,
                &format!("Other Library {index}"),
                (4.0, false, 100_000 + index),
            )
            .await;
        }
        let scoped_a_after_b = progress
            .list_in_progress_for_user(alice.id, Some(root_a.id), 50)
            .await
            .expect("scoped a after b");
        assert_eq!(
            scoped_a_after_b
                .iter()
                .map(|(row, _)| row.item_id)
                .collect::<Vec<_>>(),
            vec![old_id, tie_id],
            "root filter must run before ORDER BY/LIMIT"
        );

        let scoped_b = progress
            .list_in_progress_for_user(alice.id, Some(root_b.id), 50)
            .await
            .expect("scoped b");
        assert_eq!(scoped_b.len(), 50);
        assert!(scoped_b.iter().all(|(_, item)| item.root_id == root_b.id));
        assert_eq!(scoped_b[0].0.last_update_ms, 100_000 + 509);
        assert_eq!(scoped_b[49].0.last_update_ms, 100_000 + 460);
        assert!(
            scoped_b
                .windows(2)
                .all(|pair| pair[0].0.last_update_ms > pair[1].0.last_update_ms)
        );

        let global = progress
            .list_in_progress_for_user(alice.id, None, 50)
            .await
            .expect("global");
        assert_eq!(global.len(), 50);
        assert!(
            global.iter().all(|(_, item)| item.root_id == root_b.id),
            "newest unfinished rows across roots fill the page"
        );

        let all = progress
            .list_in_progress_for_user(alice.id, None, 1_000)
            .await
            .expect("all");
        assert_eq!(
            all.len(),
            512,
            "only unfinished, played, enabled audiobook rows are returned"
        );
        assert!(
            !all.iter()
                .any(|(row, _)| [audio_id, zero_id, disabled_id].contains(&row.item_id))
        );

        let disabled = progress
            .list_in_progress_for_user(alice.id, Some(disabled_root.id), 50)
            .await
            .expect("disabled root");
        assert!(
            disabled.is_empty(),
            "disabled root must never contribute in-progress rows"
        );
    }

    #[tokio::test]
    async fn progress_list_recent_visible_for_user_filters_before_limit() {
        let (database, _dir) = test_database("progress-visible-filter").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let alice = phase8b_user(&users, "alice-visible").await;
        let library = LibraryRepo::new(database.pool().clone());
        let progress = AudiobookProgressRepo::new(database.pool().clone());
        let visible_root = library
            .create_root(&NewLibraryRoot {
                name: "visible-books".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/progress-visible".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("visible root");
        let disabled_root = library
            .create_root(&NewLibraryRoot {
                name: "hidden-books".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/progress-visible-disabled".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: false,
            })
            .await
            .expect("disabled root");
        let movies_root = library
            .create_root(&NewLibraryRoot {
                name: "hidden-movies".to_owned(),
                kind: LibraryRootKind::Movies,
                path: "/library/progress-visible-movies".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("movies root");

        let old_visible = seed_progress_item(
            &library,
            &progress,
            alice.id,
            visible_root.id,
            LibraryItemType::Audiobook,
            "Old Visible",
            (5.0, false, 1_000),
        )
        .await;
        let old_finished = seed_progress_item(
            &library,
            &progress,
            alice.id,
            visible_root.id,
            LibraryItemType::Audiobook,
            "Old Finished",
            (600.0, true, 900),
        )
        .await;
        let old_zero = seed_progress_item(
            &library,
            &progress,
            alice.id,
            visible_root.id,
            LibraryItemType::Audiobook,
            "Old Zero Position",
            (0.0, false, 800),
        )
        .await;

        // 510 条更新的进度全部落在不可见条目上：禁用根目录、启用根内的 Audio、电影根。
        for index in 0..170 {
            seed_progress_item(
                &library,
                &progress,
                alice.id,
                disabled_root.id,
                LibraryItemType::Audiobook,
                &format!("Hidden Disabled {index}"),
                (10.0, false, 10_000 + index),
            )
            .await;
            seed_progress_item(
                &library,
                &progress,
                alice.id,
                visible_root.id,
                LibraryItemType::Audio,
                &format!("Hidden Audio {index}"),
                (10.0, false, 20_000 + index),
            )
            .await;
            seed_progress_item(
                &library,
                &progress,
                alice.id,
                movies_root.id,
                LibraryItemType::Movie,
                &format!("Hidden Movie {index}"),
                (10.0, false, 30_000 + index),
            )
            .await;
        }

        let unfiltered = progress
            .list_recent_for_user(alice.id, 500)
            .await
            .expect("unfiltered");
        assert_eq!(unfiltered.len(), 500);
        assert!(
            !unfiltered.iter().any(|row| row.item_id == old_visible),
            "the unfiltered recent page is crowded out by invisible rows (old behavior)"
        );

        let visible = progress
            .list_recent_visible_for_user(alice.id, 500)
            .await
            .expect("visible");
        let visible_ids: Vec<i64> = visible.iter().map(|row| row.item_id).collect();
        assert_eq!(
            visible_ids,
            vec![old_visible, old_finished, old_zero],
            "visibility filter must run before LIMIT"
        );
        // 可见的 finished 与零播放位置进度仍属于摘要（/api/me mediaProgress 语义不变）。
        assert!(visible[1].is_finished);
        assert_eq!(visible[2].current_time_secs, 0.0);

        // 再加 505 条更新的可见进度：LIMIT 500 按 last_update_ms 倒序截断。
        let mut newest_ids = Vec::with_capacity(505);
        for index in 0..505 {
            newest_ids.push(
                seed_progress_item(
                    &library,
                    &progress,
                    alice.id,
                    visible_root.id,
                    LibraryItemType::Audiobook,
                    &format!("New Visible {index}"),
                    (3.0, false, 100_000 + index),
                )
                .await,
            );
        }
        let capped = progress
            .list_recent_visible_for_user(alice.id, 500)
            .await
            .expect("capped");
        assert_eq!(capped.len(), 500);
        assert_eq!(capped[0].item_id, newest_ids[504]);
        assert_eq!(capped[0].last_update_ms, 100_000 + 504);
        assert_eq!(capped[499].item_id, newest_ids[5]);
        assert_eq!(capped[499].last_update_ms, 100_000 + 5);
        assert!(
            capped
                .windows(2)
                .all(|pair| pair[0].last_update_ms >= pair[1].last_update_ms)
        );
        assert!(
            !capped.iter().any(|row| row.item_id == old_visible),
            "older visible rows beyond the limit are dropped"
        );

        let small = progress
            .list_recent_visible_for_user(alice.id, 10)
            .await
            .expect("small");
        assert_eq!(small.len(), 10);
        assert_eq!(small[0].item_id, newest_ids[504]);
        assert_eq!(small[9].item_id, newest_ids[495]);
    }

    #[tokio::test]
    async fn update_root_rejects_strm_on_audiobooks_root_atomically() {
        let (database, _dir) = test_database("root-strm-audiobooks").await;
        let library = LibraryRepo::new(database.pool().clone());
        let books = library
            .create_root(&NewLibraryRoot {
                name: "books".to_owned(),
                kind: LibraryRootKind::Audiobooks,
                path: "/library/books-strm".to_owned(),
                strm_enabled: false,
                strm_allowed_hosts: Vec::new(),
                enabled: true,
            })
            .await
            .expect("root");
        let error = library
            .update_root(
                books.id,
                &LibraryRootPatch {
                    strm_enabled: Some(true),
                    ..LibraryRootPatch::default()
                },
            )
            .await
            .expect_err("audiobooks root must reject strm");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let unchanged = library
            .get_root(books.id)
            .await
            .expect("get")
            .expect("root");
        assert!(!unchanged.strm_enabled);

        let movies = test_root(&library, "movies-strm").await;
        library
            .update_root(
                movies.id,
                &LibraryRootPatch {
                    strm_enabled: Some(true),
                    ..LibraryRootPatch::default()
                },
            )
            .await
            .expect("movies root allows strm");
        let error = library
            .update_root(
                movies.id,
                &LibraryRootPatch {
                    kind: Some(LibraryRootKind::Audiobooks),
                    ..LibraryRootPatch::default()
                },
            )
            .await
            .expect_err("changing to audiobooks with strm enabled must be rejected");
        assert!(matches!(error, StorageError::InvalidData(_)));
        let unchanged = library
            .get_root(movies.id)
            .await
            .expect("get")
            .expect("root");
        assert_eq!(unchanged.kind, LibraryRootKind::Movies);
        assert!(unchanged.strm_enabled);
    }

    #[tokio::test]
    async fn issued_session_debug_redacts_plaintext_tokens() {
        let (database, _dir) = test_database("issued-debug").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let alice = phase8b_user(&users, "alice-debug").await;
        let emby = EmbySessionRepo::new(database.pool().clone());
        let emby_issued = emby
            .issue(&NewEmbySession {
                user_id: alice.id,
                token_version: alice.token_version,
                client_name: Some("client".to_owned()),
                device_id: Some("device".to_owned()),
                device_name: Some("name".to_owned()),
                ttl_secs: 60,
            })
            .await
            .expect("emby issue");
        let rendered = format!("{emby_issued:?}");
        assert!(rendered.contains(omni_core::REDACTED));
        assert!(!rendered.contains(emby_issued.token.as_str()));
        assert!(rendered.contains("IssuedEmbySession"));

        let abs = AbsSessionRepo::new(database.pool().clone());
        let abs_issued = abs
            .issue(&NewAbsSession {
                user_id: alice.id,
                token_version: alice.token_version,
                ttl_secs: 60,
            })
            .await
            .expect("abs issue");
        let rendered = format!("{abs_issued:?}");
        assert!(rendered.contains(omni_core::REDACTED));
        assert!(!rendered.contains(abs_issued.token.as_str()));
        assert!(rendered.contains("IssuedAbsSession"));
    }

    #[tokio::test]
    async fn upsert_progress_keeps_existing_position_unless_ticks_are_valid() {
        let (database, _dir) = test_database("play-state-upsert").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let user = users
            .create(&NewUser {
                name: "progress-user".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user");
        let library = LibraryRepo::new(database.pool().clone());
        let root = test_root(&library, "play-state").await;
        let item = |title: &str, file: &str| {
            NewLibraryItem::new(
                root.id,
                LibraryItemType::Movie,
                title,
                format!("/library/play-state/{file}"),
            )
        };
        let existing = library
            .upsert_item(&item("Existing", "existing.mkv"))
            .await
            .expect("existing item");
        let fresh_none = library
            .upsert_item(&item("Fresh None", "fresh-none.mkv"))
            .await
            .expect("fresh none item");
        let fresh_some = library
            .upsert_item(&item("Fresh Some", "fresh-some.mkv"))
            .await
            .expect("fresh some item");
        let repo = PlayStateRepo::new(database.pool().clone());

        repo.upsert_progress(user.id, existing.id, Some(10_000))
            .await
            .expect("seed progress");
        for (label, position, expected) in [
            ("missing", None, 10_000),
            ("negative", Some(-1), 10_000),
            ("zero", Some(0), 0),
            ("positive", Some(20_000), 20_000),
        ] {
            sqlx::query(
                "UPDATE user_play_states SET last_played_at = 1, updated_at = 1 WHERE user_id = ? AND item_id = ?",
            )
            .bind(user.id)
            .bind(existing.id)
            .execute(database.pool())
            .await
            .expect("age state");
            let state = repo
                .upsert_progress(user.id, existing.id, position)
                .await
                .expect("upsert progress");
            assert_eq!(state.position_ticks, expected, "{label}");
            assert!(!state.played, "{label}");
            assert_eq!(state.play_count, 0, "{label}");
            assert!(
                state.last_played_at.is_some_and(|at| at > 1),
                "{label} must update last_played_at"
            );
            assert!(state.updated_at > 1, "{label} must update updated_at");
            let resume_ids: Vec<i64> = repo
                .list_resume(user.id, 100)
                .await
                .expect("resume")
                .into_iter()
                .map(|entry| entry.item.id)
                .collect();
            assert_eq!(
                resume_ids.contains(&existing.id),
                expected > 0,
                "{label} list_resume"
            );
        }

        for (label, item_id, position, expected) in [
            ("new missing", fresh_none.id, None, 0),
            ("new positive", fresh_some.id, Some(30_000), 30_000),
        ] {
            let state = repo
                .upsert_progress(user.id, item_id, position)
                .await
                .expect("insert progress");
            assert_eq!(state.position_ticks, expected, "{label}");
            assert!(!state.played, "{label}");
            assert_eq!(state.play_count, 0, "{label}");
            assert!(state.last_played_at.is_some(), "{label}");
            assert!(state.updated_at > 0, "{label}");
        }
        let resume_ids: Vec<i64> = repo
            .list_resume(user.id, 100)
            .await
            .expect("resume")
            .into_iter()
            .map(|entry| entry.item.id)
            .collect();
        assert_eq!(resume_ids.len(), 2, "resume ids: {resume_ids:?}");
        assert!(resume_ids.contains(&existing.id));
        assert!(resume_ids.contains(&fresh_some.id));
        assert!(!resume_ids.contains(&fresh_none.id));

        repo.set_played(user.id, existing.id, true)
            .await
            .expect("mark played");
        let played = repo
            .get(user.id, existing.id)
            .await
            .expect("play state query")
            .expect("play state exists");
        assert!(played.played);
        assert_eq!(played.play_count, 1);
        for (label, position, expected) in [
            ("played missing", None, 0),
            ("played zero", Some(0), 0),
            ("played positive", Some(7_000), 7_000),
        ] {
            let state = repo
                .upsert_progress(user.id, existing.id, position)
                .await
                .expect("upsert played progress");
            assert_eq!(state.position_ticks, expected, "{label}");
            assert!(state.played, "{label} must keep played");
            assert_eq!(state.play_count, 1, "{label} must keep play_count");
        }
    }

    #[tokio::test]
    async fn session_authenticate_rejects_otp_users_for_emby_and_abs() {
        let (database, _dir) = test_database("session-otp").await;
        let users = UserRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        );
        let otp_user = users
            .create(&NewUser {
                name: "otp-user".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: true,
                otp_secret: None,
            })
            .await
            .expect("otp user");
        let emby = EmbySessionRepo::new(database.pool().clone());
        let emby_issued = emby
            .issue(&NewEmbySession {
                user_id: otp_user.id,
                token_version: otp_user.token_version,
                client_name: None,
                device_id: None,
                device_name: None,
                ttl_secs: 60,
            })
            .await
            .expect("emby issue");
        assert!(
            emby.authenticate(&emby_issued.token)
                .await
                .expect("emby auth")
                .is_none(),
            "OTP users must not authenticate with a bare Emby session"
        );
        let abs = AbsSessionRepo::new(database.pool().clone());
        let abs_issued = abs
            .issue(&NewAbsSession {
                user_id: otp_user.id,
                token_version: otp_user.token_version,
                ttl_secs: 60,
            })
            .await
            .expect("abs issue");
        assert!(
            abs.authenticate(&abs_issued.token)
                .await
                .expect("abs auth")
                .is_none(),
            "OTP users must not authenticate with a bare ABS session"
        );
    }
}
