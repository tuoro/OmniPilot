//! 下载器配置仓储：qBittorrent / Transmission 连接参数与凭据。
//!
//! `password` 列由 [`CredentialVault`] 透明加密，AAD 固定为
//! `omnipilot:v1:downloaders:password:{row_id}`。任何未以 `enc:v1:` 开头的
//! 存量值在读取时一律 fail-closed，绝不当作明文返回。

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;
use url::Url;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const DOWNLOADER_COLUMNS: &str = "id, name, kind, base_url, username, password, default_save_path, default_category, default_tags, path_mappings_json, is_default, is_active, timeout_secs, created_at, updated_at";
const MAX_TAGS: usize = 64;
const MAX_TAG_CHARS: usize = 128;
const MAX_PATH_MAPPINGS: usize = 64;
const MAX_PATH_MAPPING_BYTES: usize = 4096;

/// 下载器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloaderKind {
    /// qBittorrent WebUI API v2。
    Qbittorrent,
    /// Transmission JSON-RPC。
    Transmission,
}

impl DownloaderKind {
    /// 全部取值。
    pub const ALL: [Self; 2] = [Self::Qbittorrent, Self::Transmission];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qbittorrent => "qbittorrent",
            Self::Transmission => "transmission",
        }
    }
}

impl fmt::Display for DownloaderKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DownloaderKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| format!("unknown downloader kind: {value}"))
    }
}

/// 下载器远程路径到本地路径的显式前缀映射。
///
/// 仅用于把下载器报告的 `save_path + relative_path` 转换到本机可访问路径；
/// 不做任何目录后缀/文件名猜测。两个前缀均要求非空、无控制字符、无 `..`
/// 组件、不超过 4096 字节，末尾多余分隔符会被去除（根 `/` 与 Windows 盘符
/// 根 `C:/` 除外）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloaderPathMapping {
    /// 下载器报告的远程路径前缀。
    pub remote_prefix: String,
    /// 本机媒体库可访问的本地路径前缀。
    pub local_prefix: String,
}

/// 规范化路径映射前缀：统一分隔符为 `/`、拒绝控制字符与 `..` 组件、
/// 去除末尾多余分隔符，并校验长度上限。
fn normalize_path_mapping_prefix(raw: &str) -> Result<String, StorageError> {
    if raw.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "path mapping prefix must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "path mapping prefix must not be empty".to_owned(),
        ));
    }
    let mut normalized = trimmed.replace('\\', "/");
    if normalized.split('/').any(|part| part == "..") {
        return Err(StorageError::InvalidData(
            "path mapping prefix must not contain '..'".to_owned(),
        ));
    }
    while normalized.len() > 1 && normalized.ends_with('/') && !is_windows_drive_root(&normalized) {
        normalized.pop();
    }
    if normalized.len() > MAX_PATH_MAPPING_BYTES {
        return Err(StorageError::InvalidData(format!(
            "path mapping prefix exceeds {MAX_PATH_MAPPING_BYTES} bytes"
        )));
    }
    Ok(normalized)
}

fn is_windows_drive_root(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// 校验并规范化路径映射集合：最多 64 条，同一规范化 `remote_prefix` 不得重复。
///
/// # Errors
///
/// 任一映射不满足约束或 `remote_prefix` 重复时返回 [`StorageError::InvalidData`]。
pub fn validate_path_mappings(
    mappings: &[DownloaderPathMapping],
) -> Result<Vec<DownloaderPathMapping>, StorageError> {
    if mappings.len() > MAX_PATH_MAPPINGS {
        return Err(StorageError::InvalidData(format!(
            "too many path mappings: {} exceeds limit of {MAX_PATH_MAPPINGS}",
            mappings.len()
        )));
    }
    let mut normalized = Vec::with_capacity(mappings.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(mappings.len());
    for mapping in mappings {
        let remote_prefix = normalize_path_mapping_prefix(&mapping.remote_prefix)?;
        let local_prefix = normalize_path_mapping_prefix(&mapping.local_prefix)?;
        if !seen.insert(remote_prefix.clone()) {
            return Err(StorageError::InvalidData(format!(
                "duplicate path mapping remote_prefix: {remote_prefix}"
            )));
        }
        normalized.push(DownloaderPathMapping {
            remote_prefix,
            local_prefix,
        });
    }
    Ok(normalized)
}

fn encode_path_mappings(mappings: &[DownloaderPathMapping]) -> Result<String, StorageError> {
    let normalized = validate_path_mappings(mappings)?;
    serde_json::to_string(&normalized)
        .map_err(|error| StorageError::InvalidData(format!("invalid path_mappings JSON: {error}")))
}

/// 下载器配置记录。
///
/// `password` 在 `Debug` 与序列化输出中一律脱敏：非空值输出 `"[REDACTED]"`，
/// `None` 或空串输出 `null`。
#[derive(Clone, PartialEq)]
pub struct DownloaderRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 下载器名称（全局不区分大小写唯一）。
    pub name: String,
    /// 下载器类型。
    pub kind: DownloaderKind,
    /// 下载器 WebUI / RPC 基地址。
    pub base_url: String,
    /// 登录用户名。
    pub username: Option<String>,
    /// 登录密码（静态加密；序列化时脱敏）。
    pub password: Option<String>,
    /// 添加任务时的默认保存路径。
    pub default_save_path: Option<String>,
    /// 添加任务时的默认分类。
    pub default_category: Option<String>,
    /// 添加任务时的默认标签集合。
    pub default_tags: Vec<String>,
    /// 远程路径到本地路径的显式映射集合（默认空数组）。
    pub path_mappings: Vec<DownloaderPathMapping>,
    /// 是否为全局默认下载器（全局至多一个）。
    pub is_default: bool,
    /// 是否启用。
    pub is_active: bool,
    /// 单次请求超时秒数。
    pub timeout_secs: i64,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl fmt::Debug for DownloaderRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DownloaderRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("username", &self.username)
            .field("password", &redact_option(&self.password))
            .field("default_save_path", &self.default_save_path)
            .field("default_category", &self.default_category)
            .field("default_tags", &self.default_tags)
            .field("path_mappings", &self.path_mappings)
            .field("is_default", &self.is_default)
            .field("is_active", &self.is_active)
            .field("timeout_secs", &self.timeout_secs)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Serialize for DownloaderRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("DownloaderRecord", 15)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("kind", &self.kind)?;
        state.serialize_field("base_url", &self.base_url)?;
        state.serialize_field("username", &self.username)?;
        state.serialize_field("password", &redact_option(&self.password))?;
        state.serialize_field("default_save_path", &self.default_save_path)?;
        state.serialize_field("default_category", &self.default_category)?;
        state.serialize_field("default_tags", &self.default_tags)?;
        state.serialize_field("path_mappings", &self.path_mappings)?;
        state.serialize_field("is_default", &self.is_default)?;
        state.serialize_field("is_active", &self.is_active)?;
        state.serialize_field("timeout_secs", &self.timeout_secs)?;
        state.serialize_field("created_at", &self.created_at)?;
        state.serialize_field("updated_at", &self.updated_at)?;
        state.end()
    }
}

/// 创建下载器所需的字段集合。
#[derive(Clone)]
pub struct NewDownloader {
    /// 下载器名称（写入前去除首尾空白，不得为空）。
    pub name: String,
    /// 下载器类型。
    pub kind: DownloaderKind,
    /// 下载器 WebUI / RPC 基地址（写入前去除首尾空白）。
    pub base_url: String,
    /// 登录用户名。
    pub username: Option<String>,
    /// 登录密码；`None` 或空串不写入密文列。
    pub password: Option<String>,
    /// 添加任务时的默认保存路径。
    pub default_save_path: Option<String>,
    /// 添加任务时的默认分类。
    pub default_category: Option<String>,
    /// 添加任务时的默认标签集合。
    pub default_tags: Vec<String>,
    /// 远程路径到本地路径的显式映射集合。
    pub path_mappings: Vec<DownloaderPathMapping>,
    /// 是否为全局默认下载器。
    pub is_default: bool,
    /// 是否启用。
    pub is_active: bool,
    /// 单次请求超时秒数。
    pub timeout_secs: i64,
}

impl fmt::Debug for NewDownloader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewDownloader")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("username", &self.username)
            .field("password", &redact_option(&self.password))
            .field("default_save_path", &self.default_save_path)
            .field("default_category", &self.default_category)
            .field("default_tags", &self.default_tags)
            .field("path_mappings", &self.path_mappings)
            .field("is_default", &self.is_default)
            .field("is_active", &self.is_active)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// 下载器部分更新补丁。
///
/// 普通可空字段遵循 `None` = 保留、`Some(None)` = 清空、`Some(Some(v))` = 设置。
/// `password` 额外支持哨兵值 `"[REDACTED]"`：`Some(Some("[REDACTED]"))` 表示保留
/// 原密文；`Some(None)` 才是显式清空。
#[derive(Clone, Default)]
pub struct DownloaderPatch {
    /// 新名称（写入前去除首尾空白，不得为空）。
    pub name: Option<String>,
    /// 新下载器类型。
    pub kind: Option<DownloaderKind>,
    /// 新基地址。
    pub base_url: Option<String>,
    /// 新用户名或显式清空。
    pub username: Option<Option<String>>,
    /// 新密码、显式清空，或 `"[REDACTED]"` 哨兵表示保留。
    pub password: Option<Option<String>>,
    /// 新默认保存路径或显式清空。
    pub default_save_path: Option<Option<String>>,
    /// 新默认分类或显式清空。
    pub default_category: Option<Option<String>>,
    /// 新默认标签集合。
    pub default_tags: Option<Vec<String>>,
    /// 新路径映射集合（`Some(vec![])` 表示清空，`None` 表示保持原值）。
    pub path_mappings: Option<Vec<DownloaderPathMapping>>,
    /// 新默认下载器标记。
    pub is_default: Option<bool>,
    /// 新启用状态。
    pub is_active: Option<bool>,
    /// 新超时秒数。
    pub timeout_secs: Option<i64>,
}

impl fmt::Debug for DownloaderPatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DownloaderPatch")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("username", &redact_patch(&self.username))
            .field("password", &redact_patch(&self.password))
            .field("default_save_path", &redact_patch(&self.default_save_path))
            .field("default_category", &redact_patch(&self.default_category))
            .field("default_tags", &self.default_tags)
            .field("path_mappings", &self.path_mappings)
            .field("is_default", &self.is_default)
            .field("is_active", &self.is_active)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

fn redact_option(value: &Option<String>) -> Option<&'static str> {
    match value {
        Some(inner) if !inner.is_empty() => Some(omni_core::REDACTED),
        _ => None,
    }
}

fn redact_patch(value: &Option<Option<String>>) -> Option<Option<&'static str>> {
    value.as_ref().map(redact_option)
}

/// 校验下载器 `base_url`。
///
/// 仅接受绝对 `http`/`https` 地址且必须包含主机名；拒绝任何用户信息
/// （包括空用户名 `@`）、查询串、片段与控制字符。首尾空白会被忽略。
///
/// # Errors
///
/// 地址不满足上述约束时返回 [`StorageError::InvalidData`]。
pub fn validate_downloader_base_url(raw: &str) -> Result<(), StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "downloader base_url must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "downloader base_url must not contain control characters".to_owned(),
        ));
    }
    let Some((_, rest)) = trimmed.split_once("://") else {
        return Err(StorageError::InvalidData(
            "downloader base_url must be an absolute http(s) URL".to_owned(),
        ));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(StorageError::InvalidData(
            "downloader base_url must contain a host".to_owned(),
        ));
    }
    if authority.contains('@') {
        return Err(StorageError::InvalidData(
            "downloader base_url must not contain userinfo".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|error| {
        StorageError::InvalidData(format!("invalid downloader base_url: {error}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(StorageError::InvalidData(
            "downloader base_url must use http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(StorageError::InvalidData(
            "downloader base_url must contain a host".to_owned(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(StorageError::InvalidData(
            "downloader base_url must not contain query or fragment".to_owned(),
        ));
    }
    Ok(())
}

/// 校验并序列化标签集合：最多 64 个，每个不超过 128 个字符且不含控制字符。
pub(crate) fn encode_tags(tags: &[String]) -> Result<String, StorageError> {
    if tags.len() > MAX_TAGS {
        return Err(StorageError::InvalidData(format!(
            "too many tags: {} exceeds limit of {MAX_TAGS}",
            tags.len()
        )));
    }
    for tag in tags {
        if tag.chars().count() > MAX_TAG_CHARS {
            return Err(StorageError::InvalidData(format!(
                "tag exceeds {MAX_TAG_CHARS} characters"
            )));
        }
        if tag.chars().any(char::is_control) {
            return Err(StorageError::InvalidData(
                "tag must not contain control characters".to_owned(),
            ));
        }
    }
    serde_json::to_string(tags)
        .map_err(|error| StorageError::InvalidData(format!("invalid tags JSON: {error}")))
}

/// 下载器仓储，对应 `downloaders` 表。
#[derive(Debug, Clone)]
pub struct DownloaderRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl DownloaderRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 返回全部下载器，按 `id` 升序。
    pub async fn list_all(&self) -> Result<Vec<DownloaderRecord>, StorageError> {
        let sql = format!("SELECT {DOWNLOADER_COLUMNS} FROM downloaders ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter()
            .map(|row| downloader_from_row(row, &self.vault))
            .collect()
    }

    /// 1-based 分页返回下载器与总数。
    pub async fn list_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<DownloaderRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloaders")
            .fetch_one(self.pools.read())
            .await?;
        let sql =
            format!("SELECT {DOWNLOADER_COLUMNS} FROM downloaders ORDER BY id LIMIT ? OFFSET ?");
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let downloaders = rows
            .iter()
            .map(|row| downloader_from_row(row, &self.vault))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((downloaders, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回全部启用下载器，按 `id` 升序。
    pub async fn list_active(&self) -> Result<Vec<DownloaderRecord>, StorageError> {
        let sql =
            format!("SELECT {DOWNLOADER_COLUMNS} FROM downloaders WHERE is_active = 1 ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter()
            .map(|row| downloader_from_row(row, &self.vault))
            .collect()
    }

    /// 1-based 分页返回启用下载器（普通用户选项列表）。
    pub async fn list_active_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<DownloaderRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("page out of range".to_owned()))?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM downloaders WHERE is_active = 1")
            .fetch_one(self.pools.read())
            .await?;
        let sql = format!(
            "SELECT {DOWNLOADER_COLUMNS} FROM downloaders WHERE is_active = 1 ORDER BY id LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let downloaders = rows
            .iter()
            .map(|row| downloader_from_row(row, &self.vault))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((downloaders, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回最多 `limit`（硬上限 64）个启用下载器，按 `id` 升序。
    pub async fn list_active_limited(
        &self,
        limit: u32,
    ) -> Result<Vec<DownloaderRecord>, StorageError> {
        let limit = i64::from(limit.clamp(1, 64));
        let sql = format!(
            "SELECT {DOWNLOADER_COLUMNS} FROM downloaders WHERE is_active = 1 ORDER BY id LIMIT ?"
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .fetch_all(self.pools.read())
            .await?;
        rows.iter()
            .map(|row| downloader_from_row(row, &self.vault))
            .collect()
    }

    /// 按主键查询下载器。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<DownloaderRecord>, StorageError> {
        let sql = format!("SELECT {DOWNLOADER_COLUMNS} FROM downloaders WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        match row.as_ref() {
            Some(row) => downloader_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 返回当前启用的默认下载器（`is_default = 1 AND is_active = 1`）。
    pub async fn get_default_active(&self) -> Result<Option<DownloaderRecord>, StorageError> {
        let sql = format!(
            "SELECT {DOWNLOADER_COLUMNS} FROM downloaders \
             WHERE is_default = 1 AND is_active = 1 ORDER BY id LIMIT 1"
        );
        let row = sqlx::query(&sql).fetch_optional(self.pools.read()).await?;
        match row.as_ref() {
            Some(row) => downloader_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 创建下载器：校验名称/地址/标签，原子写入并在同一事务内加密密码。
    pub async fn create(
        &self,
        downloader: &NewDownloader,
    ) -> Result<DownloaderRecord, StorageError> {
        let name = downloader.name.trim();
        if name.is_empty() {
            return Err(StorageError::InvalidData(
                "downloader name must not be empty".to_owned(),
            ));
        }
        validate_downloader_base_url(&downloader.base_url)?;
        let base_url = downloader.base_url.trim();
        let default_tags = encode_tags(&downloader.default_tags)?;
        let path_mappings = encode_path_mappings(&downloader.path_mappings)?;
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let duplicate: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM downloaders WHERE lower(name) = lower(?))",
        )
        .bind(name)
        .fetch_one(&mut *transaction)
        .await?;
        if duplicate != 0 {
            transaction.rollback().await?;
            return Err(StorageError::DownloaderNameConflict(name.to_owned()));
        }
        if downloader.is_default {
            sqlx::query("UPDATE downloaders SET is_default = 0 WHERE is_default = 1")
                .execute(&mut *transaction)
                .await?;
        }
        let result = sqlx::query(
            "INSERT INTO downloaders (name, kind, base_url, username, password, \
             default_save_path, default_category, default_tags, path_mappings_json, is_default, is_active, \
             timeout_secs, created_at, updated_at) \
             VALUES (?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(downloader.kind.as_str())
        .bind(base_url)
        .bind(downloader.username.as_deref())
        .bind(downloader.default_save_path.as_deref())
        .bind(downloader.default_category.as_deref())
        .bind(&default_tags)
        .bind(&path_mappings)
        .bind(downloader.is_default)
        .bind(downloader.is_active)
        .bind(downloader.timeout_secs)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(|error| map_downloader_write_error(error, name))?;
        let row_id = result.last_insert_rowid();
        if let Some(plaintext) = downloader
            .password
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let encrypted =
                self.vault
                    .encrypt_field("downloaders", "password", row_id, plaintext)?;
            sqlx::query("UPDATE downloaders SET password = ? WHERE id = ?")
                .bind(&encrypted)
                .bind(row_id)
                .execute(&mut *transaction)
                .await?;
        }
        let sql = format!("SELECT {DOWNLOADER_COLUMNS} FROM downloaders WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = downloader_from_row(&row, &self.vault)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新下载器；下载器不存在返回 `Ok(None)`。
    pub async fn update(
        &self,
        id: i64,
        patch: &DownloaderPatch,
    ) -> Result<Option<DownloaderRecord>, StorageError> {
        let name = match patch.name.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(StorageError::InvalidData(
                        "downloader name must not be empty".to_owned(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let base_url = match patch.base_url.as_deref() {
            Some(raw) => {
                validate_downloader_base_url(raw)?;
                Some(raw.trim())
            }
            None => None,
        };
        let default_tags = match &patch.default_tags {
            Some(tags) => Some(encode_tags(tags)?),
            None => None,
        };
        let path_mappings = match &patch.path_mappings {
            Some(mappings) => Some(encode_path_mappings(mappings)?),
            None => None,
        };
        let password_update = password_patch_update(&self.vault, id, &patch.password)?;
        let (password_touch, password_value) = match &password_update {
            PasswordUpdate::Keep => (false, None),
            PasswordUpdate::Clear => (true, None),
            PasswordUpdate::Set(ciphertext) => (true, Some(ciphertext.as_str())),
        };
        let username_value = patch.username.as_ref().and_then(|value| value.as_deref());
        let save_path_value = patch
            .default_save_path
            .as_ref()
            .and_then(|value| value.as_deref());
        let category_value = patch
            .default_category
            .as_ref()
            .and_then(|value| value.as_deref());
        let now = unix_now();

        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM downloaders WHERE id = ?)")
                .bind(id)
                .fetch_one(&mut *transaction)
                .await?;
        if exists == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        if let Some(name) = name {
            let duplicate: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM downloaders WHERE lower(name) = lower(?) AND id <> ?)",
            )
            .bind(name)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
            if duplicate != 0 {
                transaction.rollback().await?;
                return Err(StorageError::DownloaderNameConflict(name.to_owned()));
            }
        }
        if patch.is_default == Some(true) {
            sqlx::query("UPDATE downloaders SET is_default = 0 WHERE is_default = 1")
                .execute(&mut *transaction)
                .await?;
        }
        let result = sqlx::query(
            "UPDATE downloaders SET \
                name = COALESCE(?, name), \
                kind = COALESCE(?, kind), \
                base_url = COALESCE(?, base_url), \
                username = CASE WHEN ? = 1 THEN ? ELSE username END, \
                password = CASE WHEN ? = 1 THEN ? ELSE password END, \
                default_save_path = CASE WHEN ? = 1 THEN ? ELSE default_save_path END, \
                default_category = CASE WHEN ? = 1 THEN ? ELSE default_category END, \
                default_tags = COALESCE(?, default_tags), \
                path_mappings_json = COALESCE(?, path_mappings_json), \
                is_default = COALESCE(?, is_default), \
                is_active = COALESCE(?, is_active), \
                timeout_secs = COALESCE(?, timeout_secs), \
                updated_at = ? \
             WHERE id = ?",
        )
        .bind(name)
        .bind(patch.kind.map(DownloaderKind::as_str))
        .bind(base_url)
        .bind(patch.username.is_some())
        .bind(username_value)
        .bind(password_touch)
        .bind(password_value)
        .bind(patch.default_save_path.is_some())
        .bind(save_path_value)
        .bind(patch.default_category.is_some())
        .bind(category_value)
        .bind(default_tags.as_deref())
        .bind(path_mappings.as_deref())
        .bind(patch.is_default)
        .bind(patch.is_active)
        .bind(patch.timeout_secs)
        .bind(now)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| match name {
            Some(name) if is_unique_violation(&error) => {
                StorageError::DownloaderNameConflict(name.to_owned())
            }
            _ => StorageError::Database(error),
        })?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {DOWNLOADER_COLUMNS} FROM downloaders WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => downloader_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按主键删除下载器，返回是否确实删除了记录；其下载任务由外键级联删除。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let ids_json: Option<String> = sqlx::query_scalar(
            "SELECT downloader_ids_json FROM playback_throttle_config WHERE id = 1",
        )
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(ids_json) = ids_json {
            let ids: Vec<i64> = serde_json::from_str(&ids_json).map_err(|error| {
                StorageError::CorruptData(format!(
                    "invalid playback_throttle_config.downloader_ids_json: {error}"
                ))
            })?;
            let remaining: Vec<i64> = ids.into_iter().filter(|value| *value != id).collect();
            let remaining_json = serde_json::to_string(&remaining).map_err(|error| {
                StorageError::CorruptData(format!("invalid downloader_ids JSON: {error}"))
            })?;
            sqlx::query("UPDATE playback_throttle_config SET downloader_ids_json = ? WHERE id = 1")
                .bind(remaining_json)
                .execute(&mut *transaction)
                .await?;
        }
        let result = sqlx::query("DELETE FROM downloaders WHERE id = ?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }
}

enum PasswordUpdate {
    Keep,
    Clear,
    Set(String),
}

fn password_patch_update(
    vault: &CredentialVault,
    id: i64,
    patch: &Option<Option<String>>,
) -> Result<PasswordUpdate, StorageError> {
    match patch {
        None => Ok(PasswordUpdate::Keep),
        Some(None) => Ok(PasswordUpdate::Clear),
        Some(Some(value)) if value == omni_core::REDACTED => Ok(PasswordUpdate::Keep),
        Some(Some(value)) => vault
            .encrypt_field("downloaders", "password", id, value)
            .map(PasswordUpdate::Set),
    }
}

fn decrypt_optional(
    vault: &CredentialVault,
    column: &str,
    row_id: i64,
    raw: Option<String>,
) -> Result<Option<String>, StorageError> {
    match raw {
        Some(ciphertext) => {
            if !ciphertext.starts_with(CIPHERTEXT_PREFIX) {
                return Err(StorageError::Encryption(format!(
                    "downloaders.{column} for row {row_id} is not encrypted"
                )));
            }
            vault
                .decrypt_field("downloaders", column, row_id, &ciphertext)
                .map(Some)
        }
        None => Ok(None),
    }
}

fn downloader_from_row(
    row: &SqliteRow,
    vault: &CredentialVault,
) -> Result<DownloaderRecord, StorageError> {
    let id: i64 = row.try_get("id")?;
    let kind_raw: String = row.try_get("kind")?;
    let kind = kind_raw
        .parse::<DownloaderKind>()
        .map_err(|error| StorageError::InvalidData(format!("invalid downloaders.kind: {error}")))?;
    let default_tags_raw: Option<String> = row.try_get("default_tags")?;
    let default_tags = match default_tags_raw {
        Some(text) => serde_json::from_str::<Vec<String>>(&text).map_err(|error| {
            StorageError::InvalidData(format!("invalid downloaders.default_tags JSON: {error}"))
        })?,
        None => {
            return Err(StorageError::InvalidData(
                "downloaders.default_tags must not be NULL".to_owned(),
            ));
        }
    };
    let path_mappings_raw: String = row.try_get("path_mappings_json")?;
    let path_mappings = serde_json::from_str::<Vec<DownloaderPathMapping>>(&path_mappings_raw)
        .map_err(|error| {
            StorageError::InvalidData(format!(
                "invalid downloaders.path_mappings_json JSON: {error}"
            ))
        })?;
    Ok(DownloaderRecord {
        id,
        name: row.try_get("name")?,
        kind,
        base_url: row.try_get("base_url")?,
        username: row.try_get("username")?,
        password: decrypt_optional(vault, "password", id, row.try_get("password")?)?,
        default_save_path: row.try_get("default_save_path")?,
        default_category: row.try_get("default_category")?,
        default_tags,
        path_mappings,
        is_default: row.try_get("is_default")?,
        is_active: row.try_get("is_active")?,
        timeout_secs: row.try_get("timeout_secs")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database_error) if database_error.is_unique_violation())
}

fn map_downloader_write_error(error: sqlx::Error, name: &str) -> StorageError {
    if is_unique_violation(&error) {
        StorageError::DownloaderNameConflict(name.to_owned())
    } else {
        StorageError::Database(error)
    }
}
