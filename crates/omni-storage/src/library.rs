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
use sqlx::sqlite::{SqlitePool, SqliteRow};

use crate::clock::unix_now;
use crate::error::StorageError;

/// Emby 会话默认有效期（30 天）。
pub const DEFAULT_EMBY_SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60;

const ROOT_COLUMNS: &str =
    "id, name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, created_at, updated_at";
const ITEM_COLUMNS: &str = "id, root_id, parent_id, item_type, title, sort_title, original_title, overview, year, premiere_date, season_number, episode_number, tmdb_id, douban_id, imdb_id, path, is_strm, container, file_size, file_mtime, duration_ticks, media_streams_json, chapters_json, markers_json, markers_locked, poster_path, backdrop_path, poster_url, backdrop_url, etag, created_at, updated_at";
const SESSION_COLUMNS: &str = "id, user_id, token_hash, token_version, client_name, device_id, device_name, created_at, last_active_at, expires_at";

/// 媒体库根目录类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LibraryRootKind {
    /// 电影库。
    Movies,
    /// 剧集库。
    TvShows,
    /// 音乐库。
    Music,
}

impl LibraryRootKind {
    /// 数据库与 API 使用的稳定字符串形式。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movies => "movies",
            Self::TvShows => "tvshows",
            Self::Music => "music",
        }
    }

    /// 从稳定字符串解析根目录类型。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "movies" => Some(Self::Movies),
            "tvshows" => Some(Self::TvShows),
            "music" => Some(Self::Music),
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
            poster_path: None,
            backdrop_path: None,
            poster_url: None,
            backdrop_url: None,
            etag: None,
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
            poster_path: self.poster_path.clone(),
            backdrop_path: self.backdrop_path.clone(),
            poster_url: self.poster_url.clone(),
            backdrop_url: self.backdrop_url.clone(),
            etag: self.etag.clone(),
            created_at,
            updated_at,
        }
    }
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
    /// 标题搜索关键字。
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
    /// 全部条目数量。
    pub total: u64,
}

/// 媒体库仓储。
#[derive(Debug, Clone)]
pub struct LibraryRepo {
    pool: SqlitePool,
}

impl LibraryRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// 列出全部根目录（按 ID 升序）。
    pub async fn list_roots(&self) -> Result<Vec<LibraryRoot>, StorageError> {
        let sql = format!("SELECT {ROOT_COLUMNS} FROM library_roots ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(root_from_row).collect()
    }

    /// 按 ID 查询根目录。
    pub async fn get_root(&self, id: i64) -> Result<Option<LibraryRoot>, StorageError> {
        let sql = format!("SELECT {ROOT_COLUMNS} FROM library_roots WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(root_from_row).transpose()
    }

    /// 创建根目录；路径重复返回 [`StorageError::Conflict`]。
    pub async fn create_root(&self, root: &NewLibraryRoot) -> Result<LibraryRoot, StorageError> {
        let now = unix_now();
        let hosts_json = serde_json::to_string(&root.strm_allowed_hosts)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let result = sqlx::query(
            "INSERT INTO library_roots (name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&root.name)
        .bind(root.kind.as_str())
        .bind(&root.path)
        .bind(root.strm_enabled)
        .bind(&hosts_json)
        .bind(root.enabled)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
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
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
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
        let updated_at = unix_now().max(existing.updated_at.saturating_add(1));
        sqlx::query(
            "UPDATE library_roots SET name = ?, kind = ?, path = ?, strm_enabled = ?, strm_allowed_hosts_json = ?, enabled = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&name)
        .bind(kind.as_str())
        .bind(&path)
        .bind(strm_enabled)
        .bind(&hosts_json)
        .bind(enabled)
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
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按 ID 查询媒体条目。
    pub async fn get_item(&self, id: i64) -> Result<Option<LibraryItem>, StorageError> {
        let sql = format!("SELECT {ITEM_COLUMNS} FROM library_items WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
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
            .fetch_optional(&self.pool)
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
            let rows = builder.build().fetch_all(&self.pool).await?;
            for row in &rows {
                items.push(item_from_row(row)?);
            }
        }
        Ok(items)
    }

    /// 按 `root_id + path` 原子新增或更新条目；内容未变化时不推进 `updated_at`。
    ///
    /// 使用单条 `INSERT ... ON CONFLICT(root_id, path) DO UPDATE`，并发扫描/写入不会
    /// 产生先查后写的竞态。`markers_locked = 1` 的条目保留管理员标记，扫描器草稿中的
    /// `markers` 永不覆盖它。
    pub async fn upsert_item(&self, draft: &NewLibraryItem) -> Result<LibraryItem, StorageError> {
        let now = unix_now();
        let item = draft.to_item(0, now, now);
        let streams_json = serde_json::to_string(&item.media_streams)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let chapters_json = serde_json::to_string(&item.chapters)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        let markers_json = serde_json::to_string(&item.markers)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        sqlx::query(
            "INSERT INTO library_items (root_id, parent_id, item_type, title, sort_title, original_title, overview, year, premiere_date, season_number, episode_number, tmdb_id, douban_id, imdb_id, path, is_strm, container, file_size, file_mtime, duration_ticks, media_streams_json, chapters_json, markers_json, poster_path, backdrop_path, poster_url, backdrop_url, etag, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(root_id, path) DO UPDATE SET \
             parent_id = excluded.parent_id, \
             item_type = excluded.item_type, \
             title = excluded.title, \
             sort_title = excluded.sort_title, \
             original_title = excluded.original_title, \
             overview = excluded.overview, \
             year = excluded.year, \
             premiere_date = excluded.premiere_date, \
             season_number = excluded.season_number, \
             episode_number = excluded.episode_number, \
             tmdb_id = excluded.tmdb_id, \
             douban_id = excluded.douban_id, \
             imdb_id = excluded.imdb_id, \
             is_strm = excluded.is_strm, \
             container = excluded.container, \
             file_size = excluded.file_size, \
             file_mtime = excluded.file_mtime, \
             duration_ticks = excluded.duration_ticks, \
             media_streams_json = excluded.media_streams_json, \
             chapters_json = excluded.chapters_json, \
             markers_json = CASE WHEN library_items.markers_locked = 1 THEN library_items.markers_json ELSE excluded.markers_json END, \
             poster_path = excluded.poster_path, \
             backdrop_path = excluded.backdrop_path, \
             poster_url = excluded.poster_url, \
             backdrop_url = excluded.backdrop_url, \
             etag = excluded.etag, \
             updated_at = CASE WHEN \
                 library_items.parent_id IS excluded.parent_id \
                 AND library_items.item_type = excluded.item_type \
                 AND library_items.title = excluded.title \
                 AND library_items.sort_title = excluded.sort_title \
                 AND library_items.original_title IS excluded.original_title \
                 AND library_items.overview IS excluded.overview \
                 AND library_items.year IS excluded.year \
                 AND library_items.premiere_date IS excluded.premiere_date \
                 AND library_items.season_number IS excluded.season_number \
                 AND library_items.episode_number IS excluded.episode_number \
                 AND library_items.tmdb_id IS excluded.tmdb_id \
                 AND library_items.douban_id IS excluded.douban_id \
                 AND library_items.imdb_id IS excluded.imdb_id \
                 AND library_items.is_strm = excluded.is_strm \
                 AND library_items.container IS excluded.container \
                 AND library_items.file_size IS excluded.file_size \
                 AND library_items.file_mtime IS excluded.file_mtime \
                 AND library_items.duration_ticks IS excluded.duration_ticks \
                 AND library_items.media_streams_json = excluded.media_streams_json \
                 AND library_items.chapters_json = excluded.chapters_json \
                 AND (library_items.markers_locked = 1 OR library_items.markers_json = excluded.markers_json) \
                 AND library_items.poster_path IS excluded.poster_path \
                 AND library_items.backdrop_path IS excluded.backdrop_path \
                 AND library_items.poster_url IS excluded.poster_url \
                 AND library_items.backdrop_url IS excluded.backdrop_url \
                 AND library_items.etag IS excluded.etag \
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
        .execute(&self.pool)
        .await?;
        self.find_item_by_path(draft.root_id, &draft.path)
            .await?
            .ok_or_else(|| StorageError::NotFound("library item".to_owned()))
    }

    /// 按 ID 删除媒体条目（级联删除子条目与播放状态）。
    pub async fn delete_item(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM library_items WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按 `root_id + path` 删除媒体条目。
    pub async fn delete_item_by_path(
        &self,
        root_id: i64,
        path: &str,
    ) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM library_items WHERE root_id = ? AND path = ?")
            .bind(root_id)
            .bind(path)
            .execute(&self.pool)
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
        let rows = builder.build().fetch_all(&self.pool).await?;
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
        let count: i64 = builder.build_query_scalar().fetch_one(&self.pool).await?;
        u64::try_from(count).map_err(|_| StorageError::InvalidData("negative count".to_owned()))
    }

    /// 更新条目的标准标记槽位并锁定标记（后续扫描不再覆盖）；条目不存在返回 `None`。
    pub async fn update_markers(
        &self,
        item_id: i64,
        markers: &Markers,
    ) -> Result<Option<LibraryItem>, StorageError> {
        let Some(existing) = self.get_item(item_id).await? else {
            return Ok(None);
        };
        let updated_at = unix_now().max(existing.updated_at.saturating_add(1));
        let markers_json = serde_json::to_string(markers)
            .map_err(|error| StorageError::InvalidData(error.to_string()))?;
        sqlx::query(
            "UPDATE library_items SET markers_json = ?, markers_locked = 1, updated_at = ? WHERE id = ?",
        )
        .bind(markers_json)
        .bind(updated_at)
        .bind(item_id)
        .execute(&self.pool)
        .await?;
        self.get_item(item_id).await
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
                let mut builder = QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT item_type, COUNT(*) FROM library_items WHERE root_id IN (",
                );
                for (index, id) in ids.iter().enumerate() {
                    if index > 0 {
                        builder.push(", ");
                    }
                    builder.push_bind(*id);
                }
                builder.push(") GROUP BY item_type");
                builder.build_query_as().fetch_all(&self.pool).await?
            }
            None => {
                sqlx::query_as("SELECT item_type, COUNT(*) FROM library_items GROUP BY item_type")
                    .fetch_all(&self.pool)
                    .await?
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
                _ => {}
            }
        }
        Ok(counts)
    }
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
        poster_path: row.try_get("poster_path")?,
        backdrop_path: row.try_get("backdrop_path")?,
        poster_url: row.try_get("poster_url")?,
        backdrop_url: row.try_get("backdrop_url")?,
        etag: row.try_get("etag")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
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
    pool: SqlitePool,
}

impl PlayStateRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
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
        .fetch_optional(&self.pool)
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
            let rows = builder.build().fetch_all(&self.pool).await?;
            for row in &rows {
                let state = play_state_from_row(row)?;
                states.insert(state.item_id, state);
            }
        }
        Ok(states)
    }

    /// 上报播放进度（保留已播放标记与播放次数，更新最近播放时间）。
    pub async fn upsert_progress(
        &self,
        user_id: i64,
        item_id: i64,
        position_ticks: i64,
    ) -> Result<UserPlayState, StorageError> {
        let now = unix_now();
        let position_ticks = position_ticks.max(0);
        sqlx::query(
            "INSERT INTO user_play_states (user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at) VALUES (?, ?, ?, 0, 0, ?, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET position_ticks = excluded.position_ticks, last_played_at = excluded.last_played_at, updated_at = excluded.updated_at",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(position_ticks)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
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
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query(
                "INSERT INTO user_play_states (user_id, item_id, position_ticks, played, play_count, last_played_at, updated_at) VALUES (?, ?, 0, 0, 0, NULL, ?) ON CONFLICT(user_id, item_id) DO UPDATE SET played = 0, position_ticks = 0, updated_at = excluded.updated_at",
            )
            .bind(user_id)
            .bind(item_id)
            .bind(now)
            .execute(&self.pool)
            .await?;
        }
        self.get(user_id, item_id)
            .await?
            .ok_or_else(|| StorageError::NotFound("play state".to_owned()))
    }

    /// 返回续播列表（未完成且位置大于 0，按最近播放时间倒序）。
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
        sql.push_str("p.user_id AS ps_user_id, p.position_ticks AS ps_position_ticks, p.played AS ps_played, p.play_count AS ps_play_count, p.last_played_at AS ps_last_played_at, p.updated_at AS ps_updated_at FROM user_play_states p JOIN library_items i ON i.id = p.item_id WHERE p.user_id = ? AND p.played = 0 AND p.position_ticks > 0 AND i.item_type IN ('Movie', 'Episode', 'Audio') ORDER BY COALESCE(p.last_played_at, 0) DESC, i.id ASC LIMIT ?");
        let rows = sqlx::query(&sql)
            .bind(user_id)
            .bind(limit)
            .fetch_all(&self.pool)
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
#[derive(Debug, Clone)]
pub struct IssuedEmbySession {
    /// 明文访问令牌。
    pub token: String,
    /// 持久化的会话记录（仅含摘要）。
    pub session: EmbySession,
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
    pool: SqlitePool,
}

impl EmbySessionRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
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
        .execute(&self.pool)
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
            .fetch_optional(&self.pool)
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
            "SELECT s.id, s.user_id, s.token_hash, s.token_version, s.client_name, s.device_id, s.device_name, s.created_at, s.last_active_at, s.expires_at, u.name AS user_name, u.is_active AS user_is_active, u.is_superuser AS user_is_superuser, u.token_version AS user_token_version, u.avatar AS user_avatar FROM emby_sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(&self.pool)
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
        let now = unix_now();
        if session.expires_at <= now
            || !user.is_active
            || session.token_version != user.token_version
        {
            return Ok(None);
        }
        sqlx::query("UPDATE emby_sessions SET last_active_at = ? WHERE id = ?")
            .bind(now)
            .bind(session.id)
            .execute(&self.pool)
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
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 撤销某用户的全部会话。
    pub async fn revoke_user(&self, user_id: i64) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM emby_sessions WHERE user_id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// 清理所有已过期会话。
    pub async fn prune_expired(&self) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM emby_sessions WHERE expires_at <= ?")
            .bind(unix_now())
            .execute(&self.pool)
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
        .execute(&self.pool)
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
}
