//! 媒体服务器配置仓储：Emby / Jellyfin / Plex 连接参数与 API Key。
//!
//! `api_key` 列由 [`CredentialVault`] 透明加密，AAD 固定为
//! `omnipilot:v1:media_servers:api_key:{row_id}`。任何未以 `enc:v1:` 开头的
//! 存量值在读取时一律 fail-closed，绝不当作明文返回。对外 `Debug` 与序列化
//! 输出统一脱敏为 `[REDACTED]`。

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

const MEDIA_SERVER_COLUMNS: &str =
    "id, name, kind, base_url, api_key, is_active, timeout_secs, created_at, updated_at";
const MAX_NAME_CHARS: usize = 128;
const MAX_URL_BYTES: usize = 2_048;
const MAX_API_KEY_BYTES: usize = 1_024;
const MAX_TIMEOUT_SECS: i64 = 120;

/// 媒体服务器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaServerKind {
    /// Emby。
    Emby,
    /// Jellyfin。
    Jellyfin,
    /// Plex。
    Plex,
}

impl MediaServerKind {
    /// 全部取值。
    pub const ALL: [Self; 3] = [Self::Emby, Self::Jellyfin, Self::Plex];

    /// 返回数据库与线上契约使用的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Emby => "emby",
            Self::Jellyfin => "jellyfin",
            Self::Plex => "plex",
        }
    }
}

impl fmt::Display for MediaServerKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for MediaServerKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| format!("unknown media server kind: {value}"))
    }
}

/// 媒体服务器配置记录。
///
/// `api_key` 在 `Debug` 与序列化输出中一律脱敏：非空值输出 `"[REDACTED]"`，
/// `None` 或空串输出 `null`。
#[derive(Clone, PartialEq)]
pub struct MediaServerRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 名称（全局不区分大小写唯一）。
    pub name: String,
    /// 服务器类型。
    pub kind: MediaServerKind,
    /// 服务器基地址。
    pub base_url: String,
    /// API Key（静态加密；序列化时脱敏）。
    pub api_key: Option<String>,
    /// 是否启用。
    pub is_active: bool,
    /// 单次请求超时秒数（1..=120）。
    pub timeout_secs: i64,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl fmt::Debug for MediaServerRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaServerRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &redact_option(&self.api_key))
            .field("is_active", &self.is_active)
            .field("timeout_secs", &self.timeout_secs)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Serialize for MediaServerRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("MediaServerRecord", 9)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("kind", &self.kind)?;
        state.serialize_field("base_url", &self.base_url)?;
        state.serialize_field("api_key", &redact_option(&self.api_key))?;
        state.serialize_field("is_active", &self.is_active)?;
        state.serialize_field("timeout_secs", &self.timeout_secs)?;
        state.serialize_field("created_at", &self.created_at)?;
        state.serialize_field("updated_at", &self.updated_at)?;
        state.end()
    }
}

/// 普通用户可见的启用媒体服务器选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaServerOption {
    /// 主键。
    pub id: i64,
    /// 名称。
    pub name: String,
    /// 类型。
    pub kind: MediaServerKind,
}

/// 创建媒体服务器所需的字段集合。
#[derive(Clone)]
pub struct NewMediaServer {
    /// 名称（写入前去除首尾空白，不得为空）。
    pub name: String,
    /// 服务器类型。
    pub kind: MediaServerKind,
    /// 基地址（写入前去除首尾空白）。
    pub base_url: String,
    /// API Key；`None` 或空串不写入密文列。
    pub api_key: Option<String>,
    /// 是否启用。
    pub is_active: bool,
    /// 单次请求超时秒数。
    pub timeout_secs: i64,
}

impl fmt::Debug for NewMediaServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewMediaServer")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &redact_option(&self.api_key))
            .field("is_active", &self.is_active)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// 媒体服务器部分更新补丁。
///
/// 普通可空字段遵循 `None` = 保留、`Some(None)` = 清空、`Some(Some(v))` = 设置。
/// `api_key` 额外支持哨兵值 `"[REDACTED]"`：`Some(Some("[REDACTED]"))` 表示保留
/// 原密文；`Some(None)` 才是显式清空。
#[derive(Clone, Default)]
pub struct MediaServerPatch {
    /// 新名称。
    pub name: Option<String>,
    /// 新类型。
    pub kind: Option<MediaServerKind>,
    /// 新基地址。
    pub base_url: Option<String>,
    /// 新 API Key、显式清空，或 `"[REDACTED]"` 哨兵表示保留。
    pub api_key: Option<Option<String>>,
    /// 新启用状态。
    pub is_active: Option<bool>,
    /// 新超时秒数。
    pub timeout_secs: Option<i64>,
}

impl fmt::Debug for MediaServerPatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaServerPatch")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &redact_patch(&self.api_key))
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

/// 校验媒体服务器 `base_url`：绝对 `http`/`https`、带主机名、无 userinfo/query/
/// fragment/控制字符。
///
/// # Errors
///
/// 地址不满足上述约束时返回 [`StorageError::InvalidData`]。
pub fn validate_media_server_base_url(raw: &str) -> Result<(), StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "media server base_url must not be empty".to_owned(),
        ));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(StorageError::InvalidData(format!(
            "media server base_url exceeds {MAX_URL_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "media server base_url must not contain control characters".to_owned(),
        ));
    }
    let Some((_, rest)) = trimmed.split_once("://") else {
        return Err(StorageError::InvalidData(
            "media server base_url must be an absolute http(s) URL".to_owned(),
        ));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(StorageError::InvalidData(
            "media server base_url must contain a host".to_owned(),
        ));
    }
    if authority.contains('@') {
        return Err(StorageError::InvalidData(
            "media server base_url must not contain userinfo".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|error| {
        StorageError::InvalidData(format!("invalid media server base_url: {error}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(StorageError::InvalidData(
            "media server base_url must use http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(StorageError::InvalidData(
            "media server base_url must contain a host".to_owned(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(StorageError::InvalidData(
            "media server base_url must not contain query or fragment".to_owned(),
        ));
    }
    Ok(())
}

fn validate_name(raw: &str) -> Result<&str, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidData(
            "media server name must not be empty".to_owned(),
        ));
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(StorageError::InvalidData(format!(
            "media server name exceeds {MAX_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "media server name must not contain control characters".to_owned(),
        ));
    }
    Ok(trimmed)
}

fn validate_api_key(raw: &str) -> Result<&str, StorageError> {
    if raw.len() > MAX_API_KEY_BYTES {
        return Err(StorageError::InvalidData(format!(
            "media server api_key exceeds {MAX_API_KEY_BYTES} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(StorageError::InvalidData(
            "media server api_key must not contain control characters".to_owned(),
        ));
    }
    Ok(raw)
}

fn validate_timeout(value: i64) -> Result<i64, StorageError> {
    if !(1..=MAX_TIMEOUT_SECS).contains(&value) {
        return Err(StorageError::InvalidData(format!(
            "media server timeout_secs must be between 1 and {MAX_TIMEOUT_SECS}"
        )));
    }
    Ok(value)
}

/// 媒体服务器仓储，对应 `media_servers` 表。
#[derive(Debug, Clone)]
pub struct MediaServerRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl MediaServerRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 返回全部媒体服务器，按 `id` 升序。
    pub async fn list_all(&self) -> Result<Vec<MediaServerRecord>, StorageError> {
        let sql = format!("SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers ORDER BY id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter()
            .map(|row| media_server_from_row(row, &self.vault))
            .collect()
    }

    /// 1-based 分页返回媒体服务器与总数。
    pub async fn list_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<MediaServerRecord>, u64), StorageError> {
        let (limit, offset) = page_bounds(page, page_size)?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_servers")
            .fetch_one(self.pools.read())
            .await?;
        let sql = format!(
            "SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers ORDER BY id LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let servers = rows
            .iter()
            .map(|row| media_server_from_row(row, &self.vault))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((servers, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回全部启用媒体服务器，按 `id` 升序。
    pub async fn list_active(&self) -> Result<Vec<MediaServerRecord>, StorageError> {
        let sql = format!(
            "SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers WHERE is_active = 1 ORDER BY id"
        );
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter()
            .map(|row| media_server_from_row(row, &self.vault))
            .collect()
    }

    /// 返回最多 `limit`（硬上限 64）个启用媒体服务器，按 `id` 升序。
    pub async fn list_active_limited(
        &self,
        limit: u32,
    ) -> Result<Vec<MediaServerRecord>, StorageError> {
        let limit = i64::from(limit.clamp(1, 64));
        let sql = format!(
            "SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers WHERE is_active = 1 ORDER BY id LIMIT ?"
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .fetch_all(self.pools.read())
            .await?;
        rows.iter()
            .map(|row| media_server_from_row(row, &self.vault))
            .collect()
    }

    /// 1-based 分页返回启用媒体服务器选项（不读取/解密 `api_key`）。
    pub async fn list_active_options_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<MediaServerOption>, u64), StorageError> {
        let (limit, offset) = page_bounds(page, page_size)?;
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_servers WHERE is_active = 1")
                .fetch_one(self.pools.read())
                .await?;
        let rows = sqlx::query(
            "SELECT id, name, kind FROM media_servers WHERE is_active = 1 ORDER BY id LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pools.read())
        .await?;
        let mut options = Vec::with_capacity(rows.len());
        for row in &rows {
            let kind_raw: String = row.try_get("kind")?;
            let kind = kind_raw.parse::<MediaServerKind>().map_err(|error| {
                StorageError::InvalidData(format!("invalid media_servers.kind: {error}"))
            })?;
            options.push(MediaServerOption {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                kind,
            });
        }
        Ok((options, u64::try_from(total).unwrap_or(0)))
    }

    /// 按主键查询媒体服务器。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<MediaServerRecord>, StorageError> {
        let sql = format!("SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        match row.as_ref() {
            Some(row) => media_server_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 创建媒体服务器：校验名称/地址/超时，原子写入并在同一事务内加密 API Key。
    pub async fn create(&self, server: &NewMediaServer) -> Result<MediaServerRecord, StorageError> {
        let name = validate_name(&server.name)?;
        validate_media_server_base_url(&server.base_url)?;
        let base_url = server.base_url.trim();
        let timeout_secs = validate_timeout(server.timeout_secs)?;
        let api_key = server
            .api_key
            .as_deref()
            .map(validate_api_key)
            .transpose()?
            .filter(|value| !value.is_empty());
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let duplicate: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM media_servers WHERE lower(name) = lower(?))",
        )
        .bind(name)
        .fetch_one(&mut *transaction)
        .await?;
        if duplicate != 0 {
            transaction.rollback().await?;
            return Err(StorageError::Conflict(format!(
                "media server name already exists: {name}"
            )));
        }
        let result = sqlx::query(
            "INSERT INTO media_servers (name, kind, base_url, api_key, is_active, timeout_secs, created_at, updated_at) \
             VALUES (?, ?, ?, NULL, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(server.kind.as_str())
        .bind(base_url)
        .bind(server.is_active)
        .bind(timeout_secs)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(|error| map_write_error(error, name))?;
        let row_id = result.last_insert_rowid();
        if let Some(plaintext) = api_key {
            let encrypted =
                self.vault
                    .encrypt_field("media_servers", "api_key", row_id, plaintext)?;
            sqlx::query("UPDATE media_servers SET api_key = ? WHERE id = ?")
                .bind(&encrypted)
                .bind(row_id)
                .execute(&mut *transaction)
                .await?;
        }
        let sql = format!("SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = media_server_from_row(&row, &self.vault)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新媒体服务器；不存在返回 `Ok(None)`。
    pub async fn update(
        &self,
        id: i64,
        patch: &MediaServerPatch,
    ) -> Result<Option<MediaServerRecord>, StorageError> {
        let name = match patch.name.as_deref() {
            Some(raw) => Some(validate_name(raw)?.to_owned()),
            None => None,
        };
        let base_url = match patch.base_url.as_deref() {
            Some(raw) => {
                validate_media_server_base_url(raw)?;
                Some(raw.trim().to_owned())
            }
            None => None,
        };
        let timeout_secs = patch.timeout_secs.map(validate_timeout).transpose()?;
        let api_key_update = api_key_patch_update(&self.vault, id, &patch.api_key)?;
        let (api_key_touch, api_key_value) = match &api_key_update {
            ApiKeyUpdate::Keep => (false, None),
            ApiKeyUpdate::Clear => (true, None),
            ApiKeyUpdate::Set(ciphertext) => (true, Some(ciphertext.as_str())),
        };
        let now = unix_now();

        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM media_servers WHERE id = ?)")
                .bind(id)
                .fetch_one(&mut *transaction)
                .await?;
        if exists == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        if let Some(name) = name.as_deref() {
            let duplicate: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM media_servers WHERE lower(name) = lower(?) AND id <> ?)",
            )
            .bind(name)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
            if duplicate != 0 {
                transaction.rollback().await?;
                return Err(StorageError::Conflict(format!(
                    "media server name already exists: {name}"
                )));
            }
        }
        let result = sqlx::query(
            "UPDATE media_servers SET \
                name = COALESCE(?, name), \
                kind = COALESCE(?, kind), \
                base_url = COALESCE(?, base_url), \
                api_key = CASE WHEN ? = 1 THEN ? ELSE api_key END, \
                is_active = COALESCE(?, is_active), \
                timeout_secs = COALESCE(?, timeout_secs), \
                updated_at = ? \
             WHERE id = ?",
        )
        .bind(name.as_deref())
        .bind(patch.kind.map(MediaServerKind::as_str))
        .bind(base_url.as_deref())
        .bind(api_key_touch)
        .bind(api_key_value)
        .bind(patch.is_active)
        .bind(timeout_secs)
        .bind(now)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| match name.as_deref() {
            Some(name) if is_unique_violation(&error) => {
                StorageError::Conflict(format!("media server name already exists: {name}"))
            }
            _ => StorageError::Database(error),
        })?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {MEDIA_SERVER_COLUMNS} FROM media_servers WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => media_server_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 按主键删除媒体服务器，返回是否确实删除了记录。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM media_servers WHERE id = ?")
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

enum ApiKeyUpdate {
    Keep,
    Clear,
    Set(String),
}

fn api_key_patch_update(
    vault: &CredentialVault,
    id: i64,
    patch: &Option<Option<String>>,
) -> Result<ApiKeyUpdate, StorageError> {
    match patch {
        None => Ok(ApiKeyUpdate::Keep),
        Some(None) => Ok(ApiKeyUpdate::Clear),
        Some(Some(value)) if value == omni_core::REDACTED => Ok(ApiKeyUpdate::Keep),
        Some(Some(value)) => {
            let value = validate_api_key(value)?;
            if value.is_empty() {
                return Ok(ApiKeyUpdate::Clear);
            }
            vault
                .encrypt_field("media_servers", "api_key", id, value)
                .map(ApiKeyUpdate::Set)
        }
    }
}

fn decrypt_optional(
    vault: &CredentialVault,
    row_id: i64,
    raw: Option<String>,
) -> Result<Option<String>, StorageError> {
    match raw {
        Some(ciphertext) => {
            if !ciphertext.starts_with(CIPHERTEXT_PREFIX) {
                return Err(StorageError::Encryption(format!(
                    "media_servers.api_key for row {row_id} is not encrypted"
                )));
            }
            vault
                .decrypt_field("media_servers", "api_key", row_id, &ciphertext)
                .map(Some)
        }
        None => Ok(None),
    }
}

fn media_server_from_row(
    row: &SqliteRow,
    vault: &CredentialVault,
) -> Result<MediaServerRecord, StorageError> {
    let id: i64 = row.try_get("id")?;
    let kind_raw: String = row.try_get("kind")?;
    let kind = kind_raw.parse::<MediaServerKind>().map_err(|error| {
        StorageError::InvalidData(format!("invalid media_servers.kind: {error}"))
    })?;
    Ok(MediaServerRecord {
        id,
        name: row.try_get("name")?,
        kind,
        base_url: row.try_get("base_url")?,
        api_key: decrypt_optional(vault, id, row.try_get("api_key")?)?,
        is_active: row.try_get("is_active")?,
        timeout_secs: row.try_get("timeout_secs")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database_error) if database_error.is_unique_violation())
}

fn map_write_error(error: sqlx::Error, name: &str) -> StorageError {
    if is_unique_violation(&error) {
        StorageError::Conflict(format!("media server name already exists: {name}"))
    } else {
        StorageError::Database(error)
    }
}
