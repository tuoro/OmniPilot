//! 监控目录配置仓储：源目录、目标目录、转移模式、重命名模板与覆写策略。

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use omni_core::MediaType;
use serde::{Deserialize, Serialize};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;

const WATCH_COLUMNS: &str = "id, name, source_dir, target_dir, transfer_mode, media_type, \
    rename_template, overwrite_mode, scrape_nfo, download_artwork, auto_refresh_media_servers, \
    is_active, created_at, updated_at";
const MAX_NAME_CHARS: usize = 128;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_TEMPLATE_BYTES: usize = 1_024;

/// 允许作为最终目标文件扩展名的媒体白名单（小写）。
pub const MEDIA_EXTENSIONS: [&str; 10] = [
    "mkv", "mp4", "avi", "mov", "ts", "m2ts", "iso", "wmv", "flv", "webm",
];

/// 文件转移方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    /// 硬链接；跨设备时原子降级为拷贝。
    Hardlink,
    /// 符号链接（指向规范源文件）。
    Symlink,
    /// 原子拷贝（同目录临时文件 + rename）。
    Copy,
    /// 原子移动；跨设备时拷贝后删除源文件。
    Move,
}

impl TransferMode {
    /// 全部取值。
    pub const ALL: [Self; 4] = [Self::Hardlink, Self::Symlink, Self::Copy, Self::Move];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hardlink => "hardlink",
            Self::Symlink => "symlink",
            Self::Copy => "copy",
            Self::Move => "move",
        }
    }
}

impl fmt::Display for TransferMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for TransferMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| format!("unknown transfer mode: {value}"))
    }
}

/// 目标文件已存在时的覆写策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverwriteMode {
    /// 目标已存在则跳过。
    Skip,
    /// 仅当源文件严格大于目标文件时替换。
    OverwriteLarger,
    /// 原子替换。
    Overwrite,
}

impl OverwriteMode {
    /// 全部取值。
    pub const ALL: [Self; 3] = [Self::Skip, Self::OverwriteLarger, Self::Overwrite];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::OverwriteLarger => "overwrite_larger",
            Self::Overwrite => "overwrite",
        }
    }
}

impl fmt::Display for OverwriteMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for OverwriteMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| format!("unknown overwrite mode: {value}"))
    }
}

/// 监控目录配置记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchDirectoryRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 名称（全局不区分大小写唯一）。
    pub name: String,
    /// 源目录（绝对路径）。
    pub source_dir: String,
    /// 目标目录（绝对路径）。
    pub target_dir: String,
    /// 转移方式。
    pub transfer_mode: TransferMode,
    /// 可选的媒体类型限制（`movie` / `tv`）。
    pub media_type: Option<MediaType>,
    /// 可选安全重命名模板。
    pub rename_template: Option<String>,
    /// 覆写策略。
    pub overwrite_mode: OverwriteMode,
    /// 是否写入 NFO。
    pub scrape_nfo: bool,
    /// 是否下载封面/背景图。
    pub download_artwork: bool,
    /// 转移完成后是否自动刷新媒体服务器。
    pub auto_refresh_media_servers: bool,
    /// 是否启用（仅启用的目录会被 watcher 监听）。
    pub is_active: bool,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

/// 创建监控目录所需的字段集合。
#[derive(Debug, Clone)]
pub struct NewWatchDirectory {
    /// 名称。
    pub name: String,
    /// 源目录（绝对路径）。
    pub source_dir: String,
    /// 目标目录（绝对路径）。
    pub target_dir: String,
    /// 转移方式。
    pub transfer_mode: TransferMode,
    /// 可选的媒体类型限制。
    pub media_type: Option<MediaType>,
    /// 可选重命名模板。
    pub rename_template: Option<String>,
    /// 覆写策略。
    pub overwrite_mode: OverwriteMode,
    /// 是否写入 NFO。
    pub scrape_nfo: bool,
    /// 是否下载封面/背景图。
    pub download_artwork: bool,
    /// 转移完成后是否自动刷新媒体服务器。
    pub auto_refresh_media_servers: bool,
    /// 是否启用。
    pub is_active: bool,
}

/// 监控目录部分更新补丁。
///
/// 可空字段遵循 `None` = 保留、`Some(None)` = 清空、`Some(Some(v))` = 设置。
#[derive(Debug, Clone, Default)]
pub struct WatchDirectoryPatch {
    /// 新名称。
    pub name: Option<String>,
    /// 新源目录。
    pub source_dir: Option<String>,
    /// 新目标目录。
    pub target_dir: Option<String>,
    /// 新转移方式。
    pub transfer_mode: Option<TransferMode>,
    /// 新可空媒体类型。
    pub media_type: Option<Option<MediaType>>,
    /// 新可空重命名模板。
    pub rename_template: Option<Option<String>>,
    /// 新覆写策略。
    pub overwrite_mode: Option<OverwriteMode>,
    /// 新 NFO 写入开关。
    pub scrape_nfo: Option<bool>,
    /// 新封面下载开关。
    pub download_artwork: Option<bool>,
    /// 新自动刷新开关。
    pub auto_refresh_media_servers: Option<bool>,
    /// 新启用状态。
    pub is_active: Option<bool>,
}

/// 校验并归一化监控目录路径：必须是绝对路径、无控制字符、无 `..` 组件。
///
/// # Errors
///
/// 路径为空、过长、含控制字符、非绝对路径或含 `..` 时返回 [`StorageError::InvalidData`]。
pub fn validate_watch_path(raw: &str, field: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(format!(
            "{field} must not be empty"
        )));
    }
    if trimmed.len() > MAX_PATH_BYTES {
        return Err(StorageError::InvalidData(format!(
            "{field} exceeds {MAX_PATH_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(format!(
            "{field} must not contain control characters"
        )));
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() {
        return Err(StorageError::InvalidData(format!(
            "{field} must be an absolute path"
        )));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(StorageError::InvalidData(format!(
            "{field} must not contain parent directory components"
        )));
    }
    Ok(trimmed.to_owned())
}

/// 校验可空重命名模板的语法与长度；空串归一化为 `None`。
///
/// 允许的占位符：`{title}`、`{year}`、`{season}`、`{episode}`、`{ext}`，可带
/// 零填充格式（如 `{season:02}`，宽度 1..=6）。模板是以 `/` 分隔的相对路径，
/// 不允许空段、`.`/`..` 段、绝对路径、反斜杠或控制字符。
///
/// # Errors
///
/// 模板不合法时返回 [`StorageError::InvalidData`]。
pub fn validate_rename_template(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_TEMPLATE_BYTES {
        return Err(StorageError::InvalidData(format!(
            "rename_template exceeds {MAX_TEMPLATE_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) || trimmed.contains('\\') {
        return Err(StorageError::InvalidData(
            "rename_template must not contain control characters or backslashes".to_owned(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.ends_with('/') {
        return Err(StorageError::InvalidData(
            "rename_template must be a relative path without leading or trailing slashes"
                .to_owned(),
        ));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            return Err(StorageError::InvalidData(
                "rename_template must not contain empty path segments".to_owned(),
            ));
        }
        if segment == "." || segment == ".." {
            return Err(StorageError::InvalidData(
                "rename_template must not contain dot path segments".to_owned(),
            ));
        }
        validate_template_segment(segment)?;
    }
    let last_segment = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if !template_has_media_extension(last_segment) {
        return Err(StorageError::InvalidData(
            "rename_template target file extension must be a media extension".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// 模板最后一段是否保证生成媒体扩展名：以 `{ext}` 结尾（扩展名取自源文件白名单），
/// 或字面量扩展名属于 [`MEDIA_EXTENSIONS`]。`{title}.nfo` / `poster.jpg` 等被拒绝。
fn template_has_media_extension(segment: &str) -> bool {
    if segment.ends_with("{ext}") {
        return true;
    }
    let Some(dot) = segment.rfind('.') else {
        return false;
    };
    let extension = &segment[dot + 1..];
    if extension.is_empty() || extension.contains('{') || extension.contains('}') {
        return false;
    }
    MEDIA_EXTENSIONS
        .iter()
        .any(|allowed| extension.eq_ignore_ascii_case(allowed))
}

/// 词法规范化绝对路径（去除 `.` 与重复分隔符）。
fn normalize_watch_path(path: &str) -> PathBuf {
    let mut output = PathBuf::new();
    for component in Path::new(path).components() {
        if component != Component::CurDir {
            output.push(component.as_os_str());
        }
    }
    output
}

/// 已存在部分 canonicalize、未创建尾部保留词法组件的路径（用于重叠判断）。
fn resolved_watch_path(path: &str) -> PathBuf {
    let normalized = normalize_watch_path(path);
    if let Ok(canonical) = std::fs::canonicalize(&normalized) {
        return canonical;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = normalized.as_path();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(current) {
            let mut result = canonical;
            for part in suffix.iter().rev() {
                result.push(part);
            }
            return result;
        }
        let Some(parent) = current.parent() else {
            return normalized;
        };
        let Some(name) = current.file_name() else {
            return normalized;
        };
        suffix.push(name.to_os_string());
        current = parent;
    }
}

/// 判断两个路径是否相同或互为父子目录（词法 + 已存在部分 canonicalize）。
#[must_use]
pub fn watch_paths_overlap(first: &str, second: &str) -> bool {
    let first = resolved_watch_path(first);
    let second = resolved_watch_path(second);
    first.starts_with(&second) || second.starts_with(&first)
}

fn validate_template_segment(segment: &str) -> Result<(), StorageError> {
    let mut rest = segment;
    while let Some(open) = rest.find('{') {
        let literal = &rest[..open];
        validate_literal_segment(literal)?;
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(StorageError::InvalidData(
                "rename_template contains an unterminated placeholder".to_owned(),
            ));
        };
        let token = &after[..close];
        validate_placeholder(token)?;
        rest = &after[close + 1..];
    }
    validate_literal_segment(rest)
}

fn validate_literal_segment(literal: &str) -> Result<(), StorageError> {
    if literal.contains('{') || literal.contains('}') {
        return Err(StorageError::InvalidData(
            "rename_template contains a stray brace".to_owned(),
        ));
    }
    if literal
        .chars()
        .any(|ch| matches!(ch, '/' | '\\' | ':' | '\0') || ch.is_control())
    {
        return Err(StorageError::InvalidData(
            "rename_template literal contains forbidden characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_placeholder(token: &str) -> Result<(), StorageError> {
    let (name, format) = match token.split_once(':') {
        Some((name, format)) => (name, Some(format)),
        None => (token, None),
    };
    if !matches!(name, "title" | "year" | "season" | "episode" | "ext") {
        return Err(StorageError::InvalidData(format!(
            "rename_template contains an unknown placeholder: {name}"
        )));
    }
    if let Some(format) = format {
        if !matches!(name, "season" | "episode" | "year") {
            return Err(StorageError::InvalidData(format!(
                "rename_template placeholder {name} does not support a format specifier"
            )));
        }
        let Some(width) = format.strip_prefix('0') else {
            return Err(StorageError::InvalidData(
                "rename_template format specifier must look like :02".to_owned(),
            ));
        };
        if width.is_empty() || width.len() > 2 || !width.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(StorageError::InvalidData(
                "rename_template format specifier must look like :02".to_owned(),
            ));
        }
        let width: usize = width
            .parse()
            .map_err(|_| StorageError::InvalidData("invalid template width".to_owned()))?;
        if !(1..=6).contains(&width) {
            return Err(StorageError::InvalidData(
                "rename_template format width must be between 1 and 6".to_owned(),
            ));
        }
    }
    Ok(())
}

fn validate_name(raw: &str) -> Result<&str, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "watch directory name must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "watch directory name exceeds {MAX_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "watch directory name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed)
}

fn validate_watch_media_type(
    media_type: Option<MediaType>,
) -> Result<Option<MediaType>, StorageError> {
    match media_type {
        None => Ok(None),
        Some(MediaType::Movie) => Ok(Some(MediaType::Movie)),
        Some(MediaType::Tv) => Ok(Some(MediaType::Tv)),
        Some(other) => Err(StorageError::InvalidData(format!(
            "watch directory media_type must be movie or tv, got {other}"
        ))),
    }
}

/// 监控目录仓储，对应 `watch_directories` 表。
#[derive(Debug, Clone)]
pub struct WatchDirectoryRepo {
    pools: DbPools,
}

async fn active_watch_path_conflict(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    source: &str,
    target: &str,
    exclude_id: Option<i64>,
) -> Result<bool, StorageError> {
    let sql = match exclude_id {
        Some(_) => {
            "SELECT source_dir, target_dir FROM watch_directories WHERE is_active = 1 AND id <> ?"
        }
        None => "SELECT source_dir, target_dir FROM watch_directories WHERE is_active = 1",
    };
    let mut query = sqlx::query(sql);
    if let Some(id) = exclude_id {
        query = query.bind(id);
    }
    let rows = query.fetch_all(&mut **transaction).await?;
    for row in rows {
        let other_source: String = row.try_get("source_dir")?;
        let other_target: String = row.try_get("target_dir")?;
        if watch_paths_overlap(source, &other_source)
            || watch_paths_overlap(target, &other_source)
            || watch_paths_overlap(source, &other_target)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

impl WatchDirectoryRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>) -> Self {
        Self { pools: pool.into() }
    }

    /// 返回全部监控目录，按 `id` 升序。
    pub async fn list_all(&self) -> Result<Vec<WatchDirectoryRecord>, StorageError> {
        let sql = format!("SELECT {WATCH_COLUMNS} FROM watch_directories ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(watch_directory_from_row).collect()
    }

    /// 1-based 分页返回监控目录与总数。
    pub async fn list_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<WatchDirectoryRecord>, u64), StorageError> {
        let (limit, offset) = page_bounds(page, page_size)?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM watch_directories")
            .fetch_one(self.pools.read())
            .await?;
        let sql =
            format!("SELECT {WATCH_COLUMNS} FROM watch_directories ORDER BY id LIMIT ? OFFSET ?");
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let items = rows
            .iter()
            .map(watch_directory_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回全部启用监控目录，按 `id` 升序。
    pub async fn list_active(&self) -> Result<Vec<WatchDirectoryRecord>, StorageError> {
        let sql = format!(
            "SELECT {WATCH_COLUMNS} FROM watch_directories WHERE is_active = 1 ORDER BY id"
        );
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter().map(watch_directory_from_row).collect()
    }

    /// 按主键查询监控目录。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<WatchDirectoryRecord>, StorageError> {
        let sql = format!("SELECT {WATCH_COLUMNS} FROM watch_directories WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        row.as_ref().map(watch_directory_from_row).transpose()
    }

    /// 创建监控目录。
    pub async fn create(
        &self,
        watch: &NewWatchDirectory,
    ) -> Result<WatchDirectoryRecord, StorageError> {
        let name = validate_name(&watch.name)?;
        let source_dir = validate_watch_path(&watch.source_dir, "source_dir")?;
        let target_dir = validate_watch_path(&watch.target_dir, "target_dir")?;
        let media_type = validate_watch_media_type(watch.media_type)?;
        let rename_template = validate_rename_template(watch.rename_template.as_deref())?;
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let duplicate: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM watch_directories WHERE lower(name) = lower(?))",
        )
        .bind(name)
        .fetch_one(&mut *transaction)
        .await?;
        if duplicate != 0 {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(format!(
                "watch directory name already exists: {name}"
            )));
        }
        if watch_paths_overlap(&source_dir, &target_dir) {
            transaction.rollback().await?;
            return Err(StorageError::InvalidData(
                "source_dir and target_dir must not overlap".to_owned(),
            ));
        }
        if watch.is_active
            && active_watch_path_conflict(&mut transaction, &source_dir, &target_dir, None).await?
        {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(
                "an active watch directory already overlaps this source_dir or target_dir"
                    .to_owned(),
            ));
        }
        let result = sqlx::query(
            "INSERT INTO watch_directories (name, source_dir, target_dir, transfer_mode, media_type, \
             rename_template, overwrite_mode, scrape_nfo, download_artwork, auto_refresh_media_servers, \
             is_active, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(&source_dir)
        .bind(&target_dir)
        .bind(watch.transfer_mode.as_str())
        .bind(media_type.map(MediaType::as_str))
        .bind(rename_template.as_deref())
        .bind(watch.overwrite_mode.as_str())
        .bind(watch.scrape_nfo)
        .bind(watch.download_artwork)
        .bind(watch.auto_refresh_media_servers)
        .bind(watch.is_active)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(|error| map_write_error(error, name))?;
        let row_id = result.last_insert_rowid();
        let sql = format!("SELECT {WATCH_COLUMNS} FROM watch_directories WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = watch_directory_from_row(&row)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新监控目录；不存在返回 `Ok(None)`。
    pub async fn update(
        &self,
        id: i64,
        patch: &WatchDirectoryPatch,
    ) -> Result<Option<WatchDirectoryRecord>, StorageError> {
        let name = match patch.name.as_deref() {
            Some(raw) => Some(validate_name(raw)?.to_owned()),
            None => None,
        };
        let source_dir = patch
            .source_dir
            .as_deref()
            .map(|raw| validate_watch_path(raw, "source_dir"))
            .transpose()?;
        let target_dir = patch
            .target_dir
            .as_deref()
            .map(|raw| validate_watch_path(raw, "target_dir"))
            .transpose()?;
        let media_type = match patch.media_type {
            Some(value) => Some(validate_watch_media_type(value)?),
            None => None,
        };
        let rename_template = match &patch.rename_template {
            Some(value) => Some(validate_rename_template(value.as_deref())?),
            None => None,
        };
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM watch_directories WHERE id = ?)")
                .bind(id)
                .fetch_one(&mut *transaction)
                .await?;
        if exists == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let existing_sql = format!("SELECT {WATCH_COLUMNS} FROM watch_directories WHERE id = ?");
        let existing_row = sqlx::query(&existing_sql)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        let existing = watch_directory_from_row(&existing_row)?;
        let effective_source = source_dir.as_deref().unwrap_or(&existing.source_dir);
        let effective_target = target_dir.as_deref().unwrap_or(&existing.target_dir);
        let effective_active = patch.is_active.unwrap_or(existing.is_active);
        if watch_paths_overlap(effective_source, effective_target) {
            transaction.rollback().await?;
            return Err(StorageError::InvalidData(
                "source_dir and target_dir must not overlap".to_owned(),
            ));
        }
        if effective_active
            && active_watch_path_conflict(
                &mut transaction,
                effective_source,
                effective_target,
                Some(id),
            )
            .await?
        {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(
                "an active watch directory already overlaps this source_dir or target_dir"
                    .to_owned(),
            ));
        }
        if let Some(name) = name.as_deref() {
            let duplicate: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM watch_directories WHERE lower(name) = lower(?) AND id <> ?)",
            )
            .bind(name)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
            if duplicate != 0 {
                transaction.rollback().await?;
                return Err(StorageError::Conflict(format!(
                    "watch directory name already exists: {name}"
                )));
            }
        }
        let (media_type_set, media_type_value) = match media_type {
            None => (false, None),
            Some(value) => (true, value.map(MediaType::as_str)),
        };
        let (template_set, template_value) = match rename_template {
            None => (false, None),
            Some(value) => (true, value),
        };
        let result = sqlx::query(
            "UPDATE watch_directories SET \
                name = COALESCE(?, name), \
                source_dir = COALESCE(?, source_dir), \
                target_dir = COALESCE(?, target_dir), \
                transfer_mode = COALESCE(?, transfer_mode), \
                media_type = CASE WHEN ? = 1 THEN ? ELSE media_type END, \
                rename_template = CASE WHEN ? = 1 THEN ? ELSE rename_template END, \
                overwrite_mode = COALESCE(?, overwrite_mode), \
                scrape_nfo = COALESCE(?, scrape_nfo), \
                download_artwork = COALESCE(?, download_artwork), \
                auto_refresh_media_servers = COALESCE(?, auto_refresh_media_servers), \
                is_active = COALESCE(?, is_active), \
                updated_at = ? \
             WHERE id = ?",
        )
        .bind(name.as_deref())
        .bind(source_dir.as_deref())
        .bind(target_dir.as_deref())
        .bind(patch.transfer_mode.map(TransferMode::as_str))
        .bind(media_type_set)
        .bind(media_type_value)
        .bind(template_set)
        .bind(template_value.as_deref())
        .bind(patch.overwrite_mode.map(OverwriteMode::as_str))
        .bind(patch.scrape_nfo)
        .bind(patch.download_artwork)
        .bind(patch.auto_refresh_media_servers)
        .bind(patch.is_active)
        .bind(now)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| match name.as_deref() {
            Some(name) if is_unique_violation(&error) => {
                StorageError::Conflict(format!("watch directory name already exists: {name}"))
            }
            _ => StorageError::Database(error),
        })?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {WATCH_COLUMNS} FROM watch_directories WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => watch_directory_from_row(row).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按主键删除监控目录，返回是否确实删除了记录。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM watch_directories WHERE id = ?")
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

fn page_bounds(page: u32, page_size: u32) -> Result<(i64, i64), StorageError> {
    let page = u64::from(page.max(1));
    let page_size = u64::from(page_size.max(1));
    let offset = (page - 1).saturating_mul(page_size);
    let limit = i64::try_from(page_size)
        .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
    let offset = i64::try_from(offset)
        .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
    Ok((limit, offset))
}

fn parse_media_type(raw: Option<String>) -> Result<Option<MediaType>, StorageError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let media_type = value.parse::<MediaType>().map_err(|error| {
                StorageError::InvalidData(format!("invalid watch_directories.media_type: {error}"))
            })?;
            validate_watch_media_type(Some(media_type))
        }
    }
}

fn watch_directory_from_row(row: &SqliteRow) -> Result<WatchDirectoryRecord, StorageError> {
    let transfer_raw: String = row.try_get("transfer_mode")?;
    let transfer_mode = transfer_raw.parse::<TransferMode>().map_err(|error| {
        StorageError::InvalidData(format!("invalid watch_directories.transfer_mode: {error}"))
    })?;
    let overwrite_raw: String = row.try_get("overwrite_mode")?;
    let overwrite_mode = overwrite_raw.parse::<OverwriteMode>().map_err(|error| {
        StorageError::InvalidData(format!("invalid watch_directories.overwrite_mode: {error}"))
    })?;
    Ok(WatchDirectoryRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        source_dir: row.try_get("source_dir")?,
        target_dir: row.try_get("target_dir")?,
        transfer_mode,
        media_type: parse_media_type(row.try_get("media_type")?)?,
        rename_template: row.try_get("rename_template")?,
        overwrite_mode,
        scrape_nfo: row.try_get("scrape_nfo")?,
        download_artwork: row.try_get("download_artwork")?,
        auto_refresh_media_servers: row.try_get("auto_refresh_media_servers")?,
        is_active: row.try_get("is_active")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database_error) if database_error.is_unique_violation())
}

fn map_write_error(error: sqlx::Error, name: &str) -> StorageError {
    if is_unique_violation(&error) {
        StorageError::Conflict(format!("watch directory name already exists: {name}"))
    } else {
        StorageError::Database(error)
    }
}
