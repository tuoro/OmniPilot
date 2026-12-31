use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use serde_json::Value;
use sqlx::Row as _;
use sqlx::sqlite::SqliteRow;

use crate::clock::unix_now;
use crate::database::DbPools;
use crate::error::StorageError;
use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

const SITE_COLUMNS: &str = "id, name, domain, url, priority, rss, cookie, ua, apikey, token, \"filter\", note, limit_interval, limit_count, limit_seconds, timeout, is_active, updated_at";

/// 将域名/站点地址归一化为小写域名键。
#[must_use]
pub fn normalize_domain(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let without_slashes = without_scheme
        .strip_prefix("//")
        .unwrap_or(without_scheme)
        .trim_start_matches('/');
    let authority = without_slashes
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_slashes);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.trim().trim_end_matches('.').trim().to_lowercase()
}

/// 站点配置记录。
///
/// `rss` / `cookie` / `apikey` / `token` 在 `Debug` 与序列化输出中一律脱敏。
#[derive(Clone, PartialEq)]
pub struct SiteRecord {
    /// 数据库自增主键。
    pub id: i64,
    /// 站点名称。
    pub name: String,
    /// 归一化后的站点域名键。
    pub domain: String,
    /// 站点访问地址。
    pub url: String,
    /// 搜索优先级，数值越小越靠前。
    pub priority: i64,
    /// RSS 地址；序列化时脱敏。
    pub rss: Option<String>,
    /// 登录 Cookie；序列化时脱敏。
    pub cookie: Option<String>,
    /// 请求使用的 User-Agent。
    pub ua: Option<String>,
    /// 接口认证 API Key；序列化时脱敏。
    pub apikey: Option<String>,
    /// 接口认证令牌；序列化时脱敏。
    pub token: Option<String>,
    /// 站点过滤规则。
    pub filter: Option<String>,
    /// 附加配置 JSON（解析器 schema、选择器等）。
    pub note: Option<Value>,
    /// 流控统计窗口长度（秒）。
    pub limit_interval: Option<i64>,
    /// 流控窗口内允许的最大请求数。
    pub limit_count: Option<i64>,
    /// 相邻请求的最小间隔（秒）。
    pub limit_seconds: Option<i64>,
    /// 单次站点请求的超时秒数。
    pub timeout: i64,
    /// 是否启用。
    pub is_active: bool,
    /// 最近修改时间（Unix 秒）。
    pub updated_at: i64,
}

impl SiteRecord {
    /// 是否配置了非空（去除空白后）的 RSS 地址。
    #[cfg(test)]
    #[must_use]
    pub fn is_rss(&self) -> bool {
        self.rss
            .as_deref()
            .is_some_and(|rss| !rss.trim().is_empty())
    }
}

/// 创建站点所需的字段集合。
#[derive(Clone)]
pub struct NewSite {
    /// 站点名称。
    pub name: String,
    /// 域名或站点地址，写入前会被归一化。
    pub domain: String,
    /// 站点访问地址。
    pub url: String,
    /// 搜索优先级，数值越小越靠前。
    pub priority: i64,
    /// RSS 地址。
    pub rss: Option<String>,
    /// 登录 Cookie。
    pub cookie: Option<String>,
    /// 请求使用的 User-Agent。
    pub ua: Option<String>,
    /// 接口认证 API Key。
    pub apikey: Option<String>,
    /// 接口认证令牌。
    pub token: Option<String>,
    /// 站点过滤规则。
    pub filter: Option<String>,
    /// 附加配置 JSON。
    pub note: Option<Value>,
    /// 流控统计窗口长度（秒）。
    pub limit_interval: Option<i64>,
    /// 流控窗口内允许的最大请求数。
    pub limit_count: Option<i64>,
    /// 相邻请求的最小间隔（秒）。
    pub limit_seconds: Option<i64>,
    /// 单次站点请求的超时秒数。
    pub timeout: i64,
    /// 是否启用。
    pub is_active: bool,
}

/// 站点部分更新补丁。
#[derive(Clone, Default)]
pub struct SitePatch {
    /// 新站点名称。
    pub name: Option<String>,
    /// 新域名（写入前归一化）。
    pub domain: Option<String>,
    /// 新站点地址。
    pub url: Option<String>,
    /// 新优先级。
    pub priority: Option<i64>,
    /// 新 RSS 地址或显式清空。
    pub rss: Option<Option<String>>,
    /// 新 Cookie 或显式清空。
    pub cookie: Option<Option<String>>,
    /// 新 User-Agent 或显式清空。
    pub ua: Option<Option<String>>,
    /// 新 API Key 或显式清空。
    pub apikey: Option<Option<String>>,
    /// 新令牌或显式清空。
    pub token: Option<Option<String>>,
    /// 新过滤规则或显式清空。
    pub filter: Option<Option<String>>,
    /// 新附加配置 JSON 或显式清空。
    pub note: Option<Option<Value>>,
    /// 新流控窗口长度或显式清空。
    pub limit_interval: Option<Option<i64>>,
    /// 新流控请求数上限或显式清空。
    pub limit_count: Option<Option<i64>>,
    /// 新流控最小间隔或显式清空。
    pub limit_seconds: Option<Option<i64>>,
    /// 新超时秒数。
    pub timeout: Option<i64>,
    /// 新启用状态。
    pub is_active: Option<bool>,
}

impl fmt::Debug for NewSite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewSite")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("url", &redact_sensitive_query(&self.url))
            .field("priority", &self.priority)
            .field("rss", &redact_option(&self.rss))
            .field("cookie", &redact_option(&self.cookie))
            .field("ua", &self.ua)
            .field("apikey", &redact_option(&self.apikey))
            .field("token", &redact_option(&self.token))
            .field("filter", &self.filter)
            .field("note", &self.note.as_ref().map(redact_note_value))
            .field("limit_interval", &self.limit_interval)
            .field("limit_count", &self.limit_count)
            .field("limit_seconds", &self.limit_seconds)
            .field("timeout", &self.timeout)
            .field("is_active", &self.is_active)
            .finish()
    }
}

impl fmt::Debug for SitePatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SitePatch")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("url", &self.url.as_deref().map(redact_sensitive_query))
            .field("priority", &self.priority)
            .field("rss", &redact_patch(&self.rss))
            .field("cookie", &redact_patch(&self.cookie))
            .field("ua", &self.ua)
            .field("apikey", &redact_patch(&self.apikey))
            .field("token", &redact_patch(&self.token))
            .field("filter", &self.filter)
            .field(
                "note",
                &self
                    .note
                    .as_ref()
                    .map(|note| note.as_ref().map(redact_note_value)),
            )
            .field("limit_interval", &self.limit_interval)
            .field("limit_count", &self.limit_count)
            .field("limit_seconds", &self.limit_seconds)
            .field("timeout", &self.timeout)
            .field("is_active", &self.is_active)
            .finish()
    }
}

impl fmt::Debug for SiteRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SiteRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("url", &redact_sensitive_query(&self.url))
            .field("priority", &self.priority)
            .field("rss", &redact_option(&self.rss))
            .field("cookie", &redact_option(&self.cookie))
            .field("ua", &self.ua)
            .field("apikey", &redact_option(&self.apikey))
            .field("token", &redact_option(&self.token))
            .field("filter", &self.filter)
            .field("note", &self.note.as_ref().map(redact_note_value))
            .field("limit_interval", &self.limit_interval)
            .field("limit_count", &self.limit_count)
            .field("limit_seconds", &self.limit_seconds)
            .field("timeout", &self.timeout)
            .field("is_active", &self.is_active)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl Serialize for SiteRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("SiteRecord", 18)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("domain", &self.domain)?;
        state.serialize_field("url", &redact_sensitive_query(&self.url))?;
        state.serialize_field("priority", &self.priority)?;
        state.serialize_field("rss", &redact_option(&self.rss))?;
        state.serialize_field("cookie", &redact_option(&self.cookie))?;
        state.serialize_field("ua", &self.ua)?;
        state.serialize_field("apikey", &redact_option(&self.apikey))?;
        state.serialize_field("token", &redact_option(&self.token))?;
        state.serialize_field("filter", &self.filter)?;
        state.serialize_field("note", &self.note.as_ref().map(redact_note_value))?;
        state.serialize_field("limit_interval", &self.limit_interval)?;
        state.serialize_field("limit_count", &self.limit_count)?;
        state.serialize_field("limit_seconds", &self.limit_seconds)?;
        state.serialize_field("timeout", &self.timeout)?;
        state.serialize_field("is_active", &self.is_active)?;
        state.serialize_field("updated_at", &self.updated_at)?;
        state.end()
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

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "passkey",
    "password",
    "secret",
    "authkey",
    "api_key",
    "apikey",
    "token",
    "access_token",
    "authorization",
];

fn redact_sensitive_query(input: &str) -> String {
    let Some((prefix, rest)) = input.split_once('?') else {
        return input.to_owned();
    };
    let (query, fragment) = match rest.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (rest, None),
    };
    let mut output = String::with_capacity(input.len());
    output.push_str(prefix);
    output.push('?');
    for (index, pair) in query.split('&').enumerate() {
        if index > 0 {
            output.push('&');
        }
        match split_query_pair(pair) {
            Some((key, separator, _)) if is_sensitive_query_key(key) => {
                output.push_str(key);
                output.push_str(separator);
                output.push_str(omni_core::REDACTED);
            }
            Some((key, separator, value)) => {
                if key.contains('?') {
                    output.push_str(&redact_sensitive_query(pair));
                } else {
                    output.push_str(key);
                    output.push_str(separator);
                    output.push_str(&redact_sensitive_query(value));
                }
            }
            None => output.push_str(pair),
        }
    }
    if let Some(fragment) = fragment {
        output.push('#');
        output.push_str(fragment);
    }
    output
}

fn split_query_pair(pair: &str) -> Option<(&str, &str, &str)> {
    let bytes = pair.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'=' {
            return Some((&pair[..index], &pair[index..index + 1], &pair[index + 1..]));
        }
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1] == b'3'
            && (bytes[index + 2] == b'd' || bytes[index + 2] == b'D')
        {
            return Some((&pair[..index], &pair[index..index + 3], &pair[index + 3..]));
        }
        index += 1;
    }
    None
}

fn is_sensitive_query_key(key: &str) -> bool {
    let decoded = percent_decode(key);
    SENSITIVE_QUERY_KEYS.contains(&decoded.trim().to_ascii_lowercase().as_str())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                output.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn redact_note_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_sensitive_query(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_note_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (redact_sensitive_query(key), redact_note_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// CookieCloud 同步中实际发生 Cookie 明文变更的站点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieSyncChange {
    /// 站点主键。
    pub site_id: i64,
    /// 数据库行中保存的归一化站点域名。
    pub domain: String,
    /// 数据库行中的启用状态。
    pub is_active: bool,
}

/// 站点 Cookie 更新接口所需的轻量状态。
///
/// 只包含 `id`、`domain`、解密后的 `cookie` 与 `ua`，避免为了比较 Cookie 而解密
/// 站点记录中的其他凭据字段。旧 Cookie 密文损坏时 `cookie` 为 `None`，管理员可
/// 通过 Cookie 更新接口覆盖自愈。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteCookieState {
    /// 站点主键。
    pub id: i64,
    /// 数据库行中保存的归一化站点域名。
    pub domain: String,
    /// 解密后的 Cookie；缺失、为空或密文损坏时为 `None`。
    pub cookie: Option<String>,
    /// 请求使用的 User-Agent。
    pub ua: Option<String>,
}

/// 单个输入域名按候选顺序命中的首个站点，以及确定性择优所需的排序键。
struct CookieSyncMatch {
    site_id: i64,
    stored_domain: String,
    is_active: bool,
    raw_cookie: Option<String>,
    cookie: String,
    exact_domain: bool,
    candidate_index: usize,
    input_domain: String,
}

impl CookieSyncMatch {
    /// 是否应优先于同一站点的另一个命中项。
    fn outranks(&self, other: &Self) -> bool {
        (
            !self.exact_domain,
            self.candidate_index,
            self.input_domain.as_str(),
        ) < (
            !other.exact_domain,
            other.candidate_index,
            other.input_domain.as_str(),
        )
    }
}

/// 站点仓储，对应 `sites` 表。
///
/// `rss` / `cookie` / `apikey` / `token` / `note` 由 [`CredentialVault`] 透明加密，
/// AAD 固定为 `omnipilot:v1:sites:{column}:{row_id}`。
#[derive(Debug, Clone)]
pub struct SiteRepo {
    pools: DbPools,
    vault: CredentialVault,
}

impl SiteRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: impl Into<DbPools>, vault: CredentialVault) -> Self {
        Self {
            pools: pool.into(),
            vault,
        }
    }

    /// 返回全部站点，按 `priority, id` 升序。
    pub async fn list_all(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM sites ORDER BY priority, id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect()
    }

    /// 1-based 分页返回站点与总数。
    pub async fn list_page(
        &self,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<SiteRecord>, u64), StorageError> {
        let page = u64::from(page.max(1));
        let page_size = u64::from(page_size.max(1));
        let offset = (page - 1).saturating_mul(page_size);
        let limit = i64::try_from(page_size)
            .map_err(|_| StorageError::InvalidData("page_size out of range".to_owned()))?;
        let offset = i64::try_from(offset)
            .map_err(|_| StorageError::InvalidData("pagination offset out of range".to_owned()))?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sites")
            .fetch_one(self.pools.read())
            .await?;
        let sql =
            format!("SELECT {SITE_COLUMNS} FROM sites ORDER BY priority, id LIMIT ? OFFSET ?");
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pools.read())
            .await?;
        let sites = rows
            .iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((sites, u64::try_from(total).unwrap_or(0)))
    }

    /// 返回全部启用站点，按 `priority, id` 升序。
    pub async fn list_active(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql =
            format!("SELECT {SITE_COLUMNS} FROM sites WHERE is_active = 1 ORDER BY priority, id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        rows.iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect()
    }

    /// 返回按 `priority, id` 升序的前 `limit` 个启用站点。
    pub async fn list_active_limited(&self, limit: usize) -> Result<Vec<SiteRecord>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT {SITE_COLUMNS} FROM sites WHERE is_active = 1 ORDER BY priority, id LIMIT ?"
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .fetch_all(self.pools.read())
            .await?;
        rows.iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect()
    }

    /// 返回全部 RSS 地址非空白的站点（不论是否启用），按 `priority, id` 升序。
    #[cfg(test)]
    pub async fn list_rss(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql =
            format!("SELECT {SITE_COLUMNS} FROM sites WHERE rss IS NOT NULL ORDER BY priority, id");
        let rows = sqlx::query(&sql).fetch_all(self.pools.read()).await?;
        let mut sites = Vec::with_capacity(rows.len());
        for row in &rows {
            let site = site_from_row(row, &self.vault)?;
            if site.is_rss() {
                sites.push(site);
            }
        }
        Ok(sites)
    }

    /// 按主键查询站点。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM sites WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        match row.as_ref() {
            Some(row) => site_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 按主键读取 Cookie 更新接口所需的轻量状态，仅解密 `cookie` 列。
    ///
    /// 旧 Cookie 密文损坏导致解密失败时记录警告并把 `cookie` 视为 `None`，使管理员
    /// 可以通过 Cookie 更新接口覆盖自愈；`id`、`domain` 与 `ua` 仍正常返回。站点不
    /// 存在时返回 `Ok(None)`。
    pub async fn get_cookie_state(&self, id: i64) -> Result<Option<SiteCookieState>, StorageError> {
        let row = sqlx::query("SELECT id, domain, cookie, ua FROM sites WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pools.read())
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id: i64 = row.try_get("id")?;
        let domain: String = row.try_get("domain")?;
        let ua: Option<String> = row.try_get("ua")?;
        let raw_cookie: Option<String> = row.try_get("cookie")?;
        let cookie = match raw_cookie {
            Some(raw) if !raw.is_empty() => {
                match self.vault.decrypt_field("sites", "cookie", id, &raw) {
                    Ok(plaintext) => Some(plaintext),
                    Err(error) => {
                        eprintln!(
                            "omni-storage: sites.cookie for row {id} cannot be decrypted; treating as unset: {error}"
                        );
                        None
                    }
                }
            }
            _ => None,
        };
        Ok(Some(SiteCookieState {
            id,
            domain,
            cookie,
            ua,
        }))
    }

    /// 按域名查询站点；入参会先归一化为小写域名键。
    pub async fn get_by_domain(&self, domain: &str) -> Result<Option<SiteRecord>, StorageError> {
        let normalized = normalize_domain(domain);
        let sql = format!("SELECT {SITE_COLUMNS} FROM sites WHERE domain = ?");
        let row = sqlx::query(&sql)
            .bind(&normalized)
            .fetch_optional(self.pools.read())
            .await?;
        match row.as_ref() {
            Some(row) => site_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 创建站点：域名归一化、凭据透明加密并写入 Unix 秒 `updated_at`。
    pub async fn create(&self, site: &NewSite) -> Result<SiteRecord, StorageError> {
        validate_stored_site_url(&site.url)?;
        let domain = normalize_domain(&site.domain);
        if domain.is_empty() {
            return Err(StorageError::InvalidData(
                "site domain must not be empty".to_owned(),
            ));
        }
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let duplicate: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sites WHERE domain = ?)")
                .bind(&domain)
                .fetch_one(&mut *transaction)
                .await?;
        if duplicate != 0 {
            transaction.rollback().await?;
            return Err(StorageError::SiteDomainConflict(domain));
        }
        let result = sqlx::query(
            "INSERT INTO sites (name, domain, url, priority, rss, cookie, ua, apikey, token, \
             \"filter\", note, limit_interval, limit_count, limit_seconds, timeout, is_active, updated_at) \
             VALUES (?, ?, ?, ?, NULL, NULL, ?, NULL, NULL, ?, NULL, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&site.name)
        .bind(&domain)
        .bind(&site.url)
        .bind(site.priority)
        .bind(&site.ua)
        .bind(&site.filter)
        .bind(site.limit_interval)
        .bind(site.limit_count)
        .bind(site.limit_seconds)
        .bind(site.timeout)
        .bind(site.is_active)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(|error| map_site_write_error(error, &domain))?;
        let row_id = result.last_insert_rowid();
        let rss = encrypt_optional(&self.vault, "rss", row_id, &site.rss)?;
        let cookie = encrypt_optional(&self.vault, "cookie", row_id, &site.cookie)?;
        let apikey = encrypt_optional(&self.vault, "apikey", row_id, &site.apikey)?;
        let token = encrypt_optional(&self.vault, "token", row_id, &site.token)?;
        let note_cipher = match &site.note {
            Some(value) => Some(self.vault.encrypt_field(
                "sites",
                "note",
                row_id,
                &encode_json(value, "note")?,
            )?),
            None => None,
        };
        sqlx::query(
            "UPDATE sites SET rss = ?, cookie = ?, apikey = ?, token = ?, note = ? WHERE id = ?",
        )
        .bind(rss.as_deref())
        .bind(cookie.as_deref())
        .bind(apikey.as_deref())
        .bind(token.as_deref())
        .bind(note_cipher.as_deref())
        .bind(row_id)
        .execute(&mut *transaction)
        .await?;
        let sql = format!("SELECT {SITE_COLUMNS} FROM sites WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = site_from_row(&row, &self.vault)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新站点；站点不存在返回 `Ok(None)`。
    pub async fn update(
        &self,
        id: i64,
        patch: &SitePatch,
    ) -> Result<Option<SiteRecord>, StorageError> {
        if let Some(url) = patch.url.as_deref() {
            validate_stored_site_url(url)?;
        }
        let domain = match patch.domain.as_deref() {
            Some(raw) => {
                let normalized = normalize_domain(raw);
                if normalized.is_empty() {
                    return Err(StorageError::InvalidData(
                        "site domain must not be empty".to_owned(),
                    ));
                }
                Some(normalized)
            }
            None => None,
        };
        let note_plain = match &patch.note {
            Some(Some(value)) => Some(Some(encode_json(value, "note")?)),
            Some(None) => Some(None),
            None => None,
        };
        let rss_value = encrypt_patch_optional(&self.vault, "rss", id, &patch.rss)?;
        let cookie_value = encrypt_patch_optional(&self.vault, "cookie", id, &patch.cookie)?;
        let apikey_value = encrypt_patch_optional(&self.vault, "apikey", id, &patch.apikey)?;
        let token_value = encrypt_patch_optional(&self.vault, "token", id, &patch.token)?;
        let note_value = match &note_plain {
            Some(Some(json)) => Some(self.vault.encrypt_field("sites", "note", id, json)?),
            Some(None) | None => None,
        };
        let ua_value = patch.ua.as_ref().and_then(|value| value.as_deref());
        let filter_value = patch.filter.as_ref().and_then(|value| value.as_deref());
        let limit_interval_value = patch.limit_interval.flatten();
        let limit_count_value = patch.limit_count.flatten();
        let limit_seconds_value = patch.limit_seconds.flatten();
        let now = unix_now();

        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sites WHERE id = ?)")
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        if exists == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        if let Some(domain) = &domain {
            let duplicate: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sites WHERE domain = ? AND id <> ?)",
            )
            .bind(domain)
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
            if duplicate != 0 {
                transaction.rollback().await?;
                return Err(StorageError::SiteDomainConflict(domain.clone()));
            }
        }
        let result = sqlx::query(
            "UPDATE sites SET \
                name = COALESCE(?, name), \
                domain = COALESCE(?, domain), \
                url = COALESCE(?, url), \
                priority = COALESCE(?, priority), \
                rss = CASE WHEN ? = 1 THEN ? ELSE rss END, \
                cookie = CASE WHEN ? = 1 THEN ? ELSE cookie END, \
                ua = CASE WHEN ? = 1 THEN ? ELSE ua END, \
                apikey = CASE WHEN ? = 1 THEN ? ELSE apikey END, \
                token = CASE WHEN ? = 1 THEN ? ELSE token END, \
                \"filter\" = CASE WHEN ? = 1 THEN ? ELSE \"filter\" END, \
                note = CASE WHEN ? = 1 THEN ? ELSE note END, \
                limit_interval = CASE WHEN ? = 1 THEN ? ELSE limit_interval END, \
                limit_count = CASE WHEN ? = 1 THEN ? ELSE limit_count END, \
                limit_seconds = CASE WHEN ? = 1 THEN ? ELSE limit_seconds END, \
                timeout = COALESCE(?, timeout), \
                is_active = COALESCE(?, is_active), \
                updated_at = ? \
             WHERE id = ?",
        )
        .bind(patch.name.as_deref())
        .bind(domain.as_deref())
        .bind(patch.url.as_deref())
        .bind(patch.priority)
        .bind(patch.rss.is_some())
        .bind(rss_value.as_deref())
        .bind(patch.cookie.is_some())
        .bind(cookie_value.as_deref())
        .bind(patch.ua.is_some())
        .bind(ua_value)
        .bind(patch.apikey.is_some())
        .bind(apikey_value.as_deref())
        .bind(patch.token.is_some())
        .bind(token_value.as_deref())
        .bind(patch.filter.is_some())
        .bind(filter_value)
        .bind(patch.note.is_some())
        .bind(note_value.as_deref())
        .bind(patch.limit_interval.is_some())
        .bind(limit_interval_value)
        .bind(patch.limit_count.is_some())
        .bind(limit_count_value)
        .bind(patch.limit_seconds.is_some())
        .bind(limit_seconds_value)
        .bind(patch.timeout)
        .bind(patch.is_active)
        .bind(now)
        .bind(id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| match &domain {
            Some(domain) if is_unique_violation(&error) => {
                StorageError::SiteDomainConflict(domain.clone())
            }
            _ => StorageError::Database(error),
        })?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SITE_COLUMNS} FROM sites WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = match row.as_ref() {
            Some(row) => site_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }?;
        transaction.commit().await?;
        Ok(updated)
    }

    /// 在单个事务内批量更新优先级并刷新 `updated_at`，返回实际更新的站点 ID。
    pub async fn update_priorities(
        &self,
        updates: &[(i64, i64)],
    ) -> Result<Vec<i64>, StorageError> {
        if updates.is_empty() {
            return Ok(Vec::new());
        }
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let mut updated_ids = Vec::new();
        for (id, priority) in updates {
            let result = sqlx::query("UPDATE sites SET priority = ?, updated_at = ? WHERE id = ?")
                .bind(priority)
                .bind(now)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
            if result.rows_affected() > 0 {
                updated_ids.push(*id);
            }
        }
        transaction.commit().await?;
        Ok(updated_ids)
    }

    /// 更新站点 Cookie，并在提供 `ua` 时一并更新 User-Agent；返回站点是否存在。
    pub async fn set_cookie(
        &self,
        id: i64,
        cookie: &str,
        ua: Option<&str>,
    ) -> Result<bool, StorageError> {
        let encrypted_cookie = self.vault.encrypt_field("sites", "cookie", id, cookie)?;
        let result = sqlx::query(
            "UPDATE sites SET cookie = ?, ua = COALESCE(?, ua), updated_at = ? WHERE id = ?",
        )
        .bind(&encrypted_cookie)
        .bind(ua)
        .bind(unix_now())
        .bind(id)
        .execute(self.pools.write())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按主键删除站点，返回是否确实删除了记录；统计行由外键级联删除。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM sites WHERE id = ?")
            .bind(id)
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 清空全部站点并返回删除条数。
    #[cfg(test)]
    pub async fn clear_all(&self) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM sites")
            .execute(self.pools.write())
            .await?;
        Ok(result.rows_affected())
    }

    /// 在单个事务内按归一化域名批量写入 Cookie，仅更新 Cookie 明文确实变化的站点。
    ///
    /// 每个输入域名按 [`cookie_match_candidates`] 的候选顺序取首个命中的站点；同一
    /// 站点被多个输入命中时，按精确域名、候选索引、输入域名键字典序确定唯一胜出项。
    /// 每个站点只解密一次旧明文、只比较一次，最多执行一次 `UPDATE` 并最多返回一条
    /// 变更。明文相同的站点不执行 `UPDATE`、不刷新 `updated_at`，也不出现在返回值
    /// 中。任一站点现有 Cookie 解密失败都会回滚整个事务并返回错误，绝不静默覆盖。
    /// 返回值按 `site_id` 升序排列。
    pub async fn sync_cookies_by_domain(
        &self,
        cookies: &HashMap<String, String>,
    ) -> Result<Vec<CookieSyncChange>, StorageError> {
        let now = unix_now();
        let mut transaction = self.pools.write().begin_with("BEGIN IMMEDIATE").await?;
        let mut inputs: Vec<(&String, &String)> = cookies.iter().collect();
        inputs.sort_by(|left, right| left.0.cmp(right.0));
        let mut winners: BTreeMap<i64, CookieSyncMatch> = BTreeMap::new();
        for (domain, cookie) in inputs {
            let normalized = normalize_domain(domain);
            if normalized.is_empty() {
                continue;
            }
            let mut matched: Option<CookieSyncMatch> = None;
            for (candidate_index, candidate) in
                cookie_match_candidates(&normalized).into_iter().enumerate()
            {
                let row =
                    sqlx::query("SELECT id, domain, cookie, is_active FROM sites WHERE domain = ?")
                        .bind(&candidate)
                        .fetch_optional(&mut *transaction)
                        .await?;
                let Some(row) = row else {
                    continue;
                };
                let stored_domain: String = row.try_get("domain")?;
                matched = Some(CookieSyncMatch {
                    site_id: row.try_get("id")?,
                    exact_domain: normalized == stored_domain,
                    stored_domain,
                    is_active: row.try_get("is_active")?,
                    raw_cookie: row.try_get("cookie")?,
                    cookie: cookie.clone(),
                    candidate_index,
                    input_domain: domain.clone(),
                });
                break;
            }
            let Some(matched) = matched else {
                continue;
            };
            let replace = match winners.get(&matched.site_id) {
                Some(current) => matched.outranks(current),
                None => true,
            };
            if replace {
                winners.insert(matched.site_id, matched);
            }
        }

        let mut changes = Vec::with_capacity(winners.len());
        for (site_id, winner) in winners {
            let existing = match winner.raw_cookie {
                Some(raw) if !raw.is_empty() => {
                    match self.vault.decrypt_field("sites", "cookie", site_id, &raw) {
                        Ok(plaintext) => Some(plaintext),
                        Err(error) => {
                            transaction.rollback().await?;
                            return Err(error);
                        }
                    }
                }
                _ => None,
            };
            if existing.as_deref() == Some(winner.cookie.as_str()) {
                continue;
            }
            let encrypted_cookie =
                self.vault
                    .encrypt_field("sites", "cookie", site_id, &winner.cookie)?;
            let result = sqlx::query("UPDATE sites SET cookie = ?, updated_at = ? WHERE id = ?")
                .bind(&encrypted_cookie)
                .bind(now)
                .bind(site_id)
                .execute(&mut *transaction)
                .await?;
            if result.rows_affected() > 0 {
                changes.push(CookieSyncChange {
                    site_id,
                    domain: winner.stored_domain,
                    is_active: winner.is_active,
                });
            }
        }
        transaction.commit().await?;
        Ok(changes)
    }
}

fn validate_stored_site_url(url: &str) -> Result<(), StorageError> {
    if url.contains('?') || url.contains('#') {
        return Err(StorageError::InvalidData(
            "site url must not contain query or fragment".to_owned(),
        ));
    }
    Ok(())
}

fn encrypt_optional(
    vault: &CredentialVault,
    column: &str,
    row_id: i64,
    value: &Option<String>,
) -> Result<Option<String>, StorageError> {
    match value {
        Some(plaintext) => vault
            .encrypt_field("sites", column, row_id, plaintext)
            .map(Some),
        None => Ok(None),
    }
}

fn encrypt_patch_optional(
    vault: &CredentialVault,
    column: &str,
    row_id: i64,
    value: &Option<Option<String>>,
) -> Result<Option<String>, StorageError> {
    match value {
        Some(Some(plaintext)) => vault
            .encrypt_field("sites", column, row_id, plaintext)
            .map(Some),
        Some(None) | None => Ok(None),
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
                    "sites.{column} for row {row_id} is not encrypted"
                )));
            }
            vault
                .decrypt_field("sites", column, row_id, &ciphertext)
                .map(Some)
        }
        None => Ok(None),
    }
}

fn site_from_row(row: &SqliteRow, vault: &CredentialVault) -> Result<SiteRecord, StorageError> {
    let id: i64 = row.try_get("id")?;
    let note_raw = decrypt_optional(vault, "note", id, row.try_get("note")?)?;
    Ok(SiteRecord {
        id,
        name: row.try_get("name")?,
        domain: row.try_get("domain")?,
        url: row.try_get("url")?,
        priority: row.try_get("priority")?,
        rss: decrypt_optional(vault, "rss", id, row.try_get("rss")?)?,
        cookie: decrypt_optional(vault, "cookie", id, row.try_get("cookie")?)?,
        ua: row.try_get("ua")?,
        apikey: decrypt_optional(vault, "apikey", id, row.try_get("apikey")?)?,
        token: decrypt_optional(vault, "token", id, row.try_get("token")?)?,
        filter: row.try_get("filter")?,
        note: decode_optional_json(note_raw, "note")?,
        limit_interval: row.try_get("limit_interval")?,
        limit_count: row.try_get("limit_count")?,
        limit_seconds: row.try_get("limit_seconds")?,
        timeout: row.try_get("timeout")?,
        is_active: row.try_get("is_active")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn encode_json(value: &Value, field: &str) -> Result<String, StorageError> {
    serde_json::to_string(value)
        .map_err(|error| StorageError::InvalidData(format!("invalid {field} JSON: {error}")))
}

fn decode_optional_json(raw: Option<String>, field: &str) -> Result<Option<Value>, StorageError> {
    raw.map(|text| {
        serde_json::from_str(&text)
            .map_err(|error| StorageError::InvalidData(format!("invalid {field} JSON: {error}")))
    })
    .transpose()
}

fn cookie_match_candidates(normalized: &str) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    for candidate in domain_candidates(normalized) {
        if !candidates.iter().any(|existing| existing == candidate) {
            candidates.push(candidate.to_owned());
        }
        let alternate = if let Some(stripped) = candidate.strip_prefix("www.") {
            stripped.to_owned()
        } else {
            format!("www.{candidate}")
        };
        if !candidates.iter().any(|existing| existing == &alternate) {
            candidates.push(alternate);
        }
    }
    candidates
}

fn domain_candidates(normalized: &str) -> Vec<&str> {
    let mut candidates = vec![normalized];
    let mut current = normalized;
    while let Some((_, parent)) = current.split_once('.') {
        if !parent.contains('.') {
            break;
        }
        candidates.push(parent);
        current = parent;
    }
    candidates
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database_error) if database_error.is_unique_violation())
}

fn map_site_write_error(error: sqlx::Error, domain: &str) -> StorageError {
    if is_unique_violation(&error) {
        StorageError::SiteDomainConflict(domain.to_owned())
    } else {
        StorageError::Database(error)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::{
        CookieSyncChange, NewSite, SitePatch, SiteRepo, cookie_match_candidates, domain_candidates,
        normalize_domain,
    };
    use crate::database::Database;
    use crate::error::StorageError;
    use crate::test_support::test_database;
    use crate::vault::{CIPHERTEXT_PREFIX, CredentialVault};

    fn new_site(name: &str, domain: &str) -> NewSite {
        NewSite {
            name: name.to_owned(),
            domain: domain.to_owned(),
            url: format!("https://{domain}"),
            priority: 1,
            rss: Some(format!("https://{domain}/rss?token=secret-rss-token")),
            cookie: Some("site-cookie-secret".to_owned()),
            ua: Some("OmniPilot/0.1".to_owned()),
            apikey: Some("site-apikey-secret".to_owned()),
            token: Some("site-token-secret".to_owned()),
            filter: Some("4K".to_owned()),
            note: Some(json!({"schema": "nexus", "url": "https://x.test/?password=secret"})),
            limit_interval: Some(60),
            limit_count: Some(10),
            limit_seconds: Some(1),
            timeout: 15,
            is_active: true,
        }
    }

    fn repo(database: &Database) -> SiteRepo {
        SiteRepo::new(
            database.pool().clone(),
            CredentialVault::generate().expect("vault"),
        )
    }

    #[test]
    fn normalize_domain_strips_scheme_path_port_and_case() {
        assert_eq!(
            normalize_domain("HTTPS://User:Pass@Example.COM:443/torrents?x=1#frag"),
            "example.com"
        );
        assert_eq!(normalize_domain("www.example.com."), "www.example.com");
        assert_eq!(normalize_domain("  https://  "), "");
        assert_eq!(
            domain_candidates("a.b.example.com"),
            ["a.b.example.com", "b.example.com", "example.com"]
        );
        let candidates = cookie_match_candidates("www.example.com");
        assert!(candidates.contains(&"example.com".to_owned()));
        assert!(candidates.contains(&"www.example.com".to_owned()));
    }

    #[tokio::test]
    async fn create_get_list_update_delete_and_clear_round_trip() {
        let (database, _dir) = test_database("site-crud").await;
        let repo = repo(&database);
        let created = repo
            .create(&new_site("Alpha", "Alpha.Example.com"))
            .await
            .expect("create");
        assert_eq!(created.domain, "alpha.example.com");
        assert_eq!(created.priority, 1);
        assert!(created.updated_at > 1_600_000_000);
        assert_eq!(
            created.note.as_ref().and_then(|v| v.get("schema")),
            Some(&json!("nexus"))
        );
        assert_eq!(
            repo.get_by_id(created.id)
                .await
                .expect("get")
                .expect("exists")
                .name,
            "Alpha"
        );
        assert_eq!(repo.list_all().await.expect("list").len(), 1);
        assert_eq!(repo.list_active().await.expect("active").len(), 1);
        assert_eq!(repo.list_rss().await.expect("rss").len(), 1);
        assert_eq!(repo.list_page(1, 20).await.expect("page").1, 1);

        sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
            .bind(created.id)
            .execute(database.pool())
            .await
            .expect("reset timestamp");
        let updated = repo
            .update(
                created.id,
                &SitePatch {
                    name: Some("Beta".to_owned()),
                    priority: Some(5),
                    cookie: Some(Some("new-cookie".to_owned())),
                    filter: Some(None),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update")
            .expect("exists");
        assert_eq!(updated.name, "Beta");
        assert_eq!(updated.priority, 5);
        assert_eq!(updated.cookie.as_deref(), Some("new-cookie"));
        assert_eq!(updated.filter, None);
        assert!(updated.updated_at > 1);
        assert!(
            repo.update(9_999, &SitePatch::default())
                .await
                .expect("update")
                .is_none()
        );

        assert!(repo.delete(created.id).await.expect("delete"));
        assert!(!repo.delete(created.id).await.expect("delete"));
        let another = repo
            .create(&new_site("Gamma", "gamma.example.com"))
            .await
            .expect("create");
        assert_eq!(repo.clear_all().await.expect("clear"), 1);
        assert!(repo.get_by_id(another.id).await.expect("get").is_none());
        database.close().await;
    }

    #[tokio::test]
    async fn credentials_and_note_are_encrypted_at_rest_and_tamper_fails_closed() {
        let (database, _dir) = test_database("site-encryption").await;
        let vault = CredentialVault::generate().expect("vault");
        let repo = SiteRepo::new(database.pool().clone(), vault.clone());
        let created = repo
            .create(&new_site("Alpha", "alpha.example.com"))
            .await
            .expect("create");
        let raw = sqlx::query_as::<
            _,
            (
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            ),
        >("SELECT rss, cookie, apikey, token, note FROM sites WHERE id = ?")
        .bind(created.id)
        .fetch_one(database.pool())
        .await
        .expect("raw row");
        for value in [&raw.0, &raw.1, &raw.2, &raw.3, &raw.4] {
            let text = value.as_deref().expect("credential present");
            assert!(text.starts_with(CIPHERTEXT_PREFIX));
            assert!(!text.contains("secret"));
            assert!(!text.contains("nexus"));
        }
        let rendered = format!("{created:?}");
        assert!(!rendered.contains("site-cookie-secret"));
        assert!(!rendered.contains("site-token-secret"));
        let serialized = serde_json::to_value(&created).expect("serialize");
        assert_eq!(serialized["cookie"], "[REDACTED]");
        assert_eq!(serialized["priority"], 1);
        assert!(serialized.get("pri").is_none());
        assert!(serialized.get("proxy").is_none());

        sqlx::query("UPDATE sites SET cookie = 'plaintext-cookie' WHERE id = ?")
            .bind(created.id)
            .execute(database.pool())
            .await
            .expect("tamper");
        assert!(matches!(
            repo.get_by_id(created.id).await,
            Err(StorageError::Encryption(_))
        ));
        database
            .migrate_credentials(&vault)
            .await
            .expect("backfill");
        assert_eq!(
            repo.get_by_id(created.id)
                .await
                .expect("get")
                .expect("exists")
                .cookie
                .as_deref(),
            Some("plaintext-cookie")
        );
        database.close().await;
    }

    #[tokio::test]
    async fn get_cookie_state_self_heals_corrupted_cookie() {
        let (database, _dir) = test_database("site-cookie-state-heal").await;
        let repo = repo(&database);
        let site = repo
            .create(&new_site("Heal", "heal.example.com"))
            .await
            .expect("site");
        let healthy = repo
            .get_cookie_state(site.id)
            .await
            .expect("state")
            .expect("exists");
        assert_eq!(healthy.id, site.id);
        assert_eq!(healthy.domain, "heal.example.com");
        assert_eq!(healthy.cookie.as_deref(), Some("site-cookie-secret"));
        assert_eq!(healthy.ua.as_deref(), Some("OmniPilot/0.1"));
        assert!(
            repo.get_cookie_state(9_999)
                .await
                .expect("missing")
                .is_none()
        );

        sqlx::query("UPDATE sites SET cookie = 'enc:v1:not-a-valid-ciphertext' WHERE id = ?")
            .bind(site.id)
            .execute(database.pool())
            .await
            .expect("corrupt cookie");
        assert!(matches!(
            repo.get_by_id(site.id).await,
            Err(StorageError::Encryption(_))
        ));
        let damaged = repo
            .get_cookie_state(site.id)
            .await
            .expect("lightweight state")
            .expect("exists");
        assert_eq!(damaged.id, site.id);
        assert_eq!(damaged.domain, "heal.example.com");
        assert_eq!(damaged.ua.as_deref(), Some("OmniPilot/0.1"));
        assert_eq!(
            damaged.cookie, None,
            "corrupted cookie must be treated as unset"
        );

        assert!(
            repo.set_cookie(site.id, "recovered-cookie", None)
                .await
                .expect("set cookie")
        );
        let loaded = repo.get_by_id(site.id).await.expect("get").expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("recovered-cookie"));
        assert_eq!(loaded.ua.as_deref(), Some("OmniPilot/0.1"));
        database.close().await;
    }

    #[tokio::test]
    async fn update_priorities_cookie_and_sync_refresh_timestamp() {
        let (database, _dir) = test_database("site-priority").await;
        let repo = repo(&database);
        let first = repo
            .create(&new_site("A", "www.example.com"))
            .await
            .expect("a");
        let second = repo
            .create(&new_site("B", "sub.example.com"))
            .await
            .expect("b");
        sqlx::query("UPDATE sites SET updated_at = 1")
            .execute(database.pool())
            .await
            .expect("reset");
        let updated_ids = repo
            .update_priorities(&[(first.id, 9), (second.id, 2), (9_999, 1)])
            .await
            .expect("priorities");
        assert_eq!(updated_ids, [first.id, second.id]);
        let loaded = repo
            .get_by_id(first.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.priority, 9);
        assert!(loaded.updated_at > 1);

        sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
            .bind(first.id)
            .execute(database.pool())
            .await
            .expect("reset");
        assert!(
            repo.set_cookie(first.id, "cookie-a", Some("UA/2"))
                .await
                .expect("cookie")
        );
        let loaded = repo
            .get_by_id(first.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("cookie-a"));
        assert_eq!(loaded.ua.as_deref(), Some("UA/2"));
        assert!(loaded.updated_at > 1);

        sqlx::query("UPDATE sites SET updated_at = 1")
            .execute(database.pool())
            .await
            .expect("reset");
        let cookies = HashMap::from([("example.com".to_owned(), "parent-cookie".to_owned())]);
        let changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
        assert_eq!(
            changes,
            [CookieSyncChange {
                site_id: first.id,
                domain: "www.example.com".to_owned(),
                is_active: true,
            }]
        );
        let loaded = repo
            .get_by_domain("www.example.com")
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("parent-cookie"));
        assert!(loaded.updated_at > 1);
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_skips_unchanged_plaintext_without_touching_updated_at() {
        let (database, _dir) = test_database("site-sync-unchanged").await;
        let repo = repo(&database);
        let site = repo
            .create(&new_site("Same", "same.example.com"))
            .await
            .expect("site");
        let raw_before: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(site.id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
            .bind(site.id)
            .execute(database.pool())
            .await
            .expect("reset");
        let cookies = HashMap::from([(
            "same.example.com".to_owned(),
            "site-cookie-secret".to_owned(),
        )]);
        let changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
        assert!(changes.is_empty());
        let loaded = repo.get_by_id(site.id).await.expect("get").expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("site-cookie-secret"));
        assert_eq!(
            loaded.updated_at, 1,
            "unchanged cookie must not refresh updated_at"
        );
        let raw_after: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(site.id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        assert_eq!(
            raw_after, raw_before,
            "unchanged cookie must not be re-encrypted"
        );
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_treats_null_and_empty_stored_cookie_as_changed() {
        let (database, _dir) = test_database("site-sync-empty").await;
        let repo = repo(&database);
        let null_site = repo
            .create(&new_site("Null", "null.example.com"))
            .await
            .expect("null site");
        sqlx::query("UPDATE sites SET cookie = NULL WHERE id = ?")
            .bind(null_site.id)
            .execute(database.pool())
            .await
            .expect("null cookie");
        let empty_site = repo
            .create(&new_site("Empty", "empty.example.com"))
            .await
            .expect("empty site");
        sqlx::query("UPDATE sites SET cookie = '' WHERE id = ?")
            .bind(empty_site.id)
            .execute(database.pool())
            .await
            .expect("empty cookie");
        let cookies = HashMap::from([
            ("null.example.com".to_owned(), "null-cookie".to_owned()),
            ("empty.example.com".to_owned(), "empty-cookie".to_owned()),
        ]);
        let mut changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
        changes.sort_by_key(|change| change.site_id);
        assert_eq!(
            changes,
            [
                CookieSyncChange {
                    site_id: null_site.id,
                    domain: "null.example.com".to_owned(),
                    is_active: true,
                },
                CookieSyncChange {
                    site_id: empty_site.id,
                    domain: "empty.example.com".to_owned(),
                    is_active: true,
                },
            ]
        );
        let loaded = repo
            .get_by_id(null_site.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("null-cookie"));
        let loaded = repo
            .get_by_id(empty_site.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("empty-cookie"));
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_updates_inactive_site_and_reports_inactive_change() {
        let (database, _dir) = test_database("site-sync-inactive").await;
        let repo = repo(&database);
        let mut new = new_site("Disabled", "disabled.example.com");
        new.cookie = Some("old-cookie".to_owned());
        new.is_active = false;
        let site = repo.create(&new).await.expect("site");
        sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
            .bind(site.id)
            .execute(database.pool())
            .await
            .expect("reset");
        let cookies = HashMap::from([("disabled.example.com".to_owned(), "new-cookie".to_owned())]);
        let changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
        assert_eq!(
            changes,
            [CookieSyncChange {
                site_id: site.id,
                domain: "disabled.example.com".to_owned(),
                is_active: false,
            }]
        );
        let loaded = repo.get_by_id(site.id).await.expect("get").expect("exists");
        assert_eq!(loaded.cookie.as_deref(), Some("new-cookie"));
        assert!(!loaded.is_active);
        assert!(
            loaded.updated_at > 1,
            "inactive cookie change must refresh updated_at"
        );
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_decryption_failure_rolls_back_every_change() {
        let (database, _dir) = test_database("site-sync-rollback").await;
        let repo = repo(&database);
        let healthy = repo
            .create(&new_site("Healthy", "healthy.example.com"))
            .await
            .expect("healthy");
        let broken = repo
            .create(&new_site("Broken", "broken.example.com"))
            .await
            .expect("broken");
        sqlx::query("UPDATE sites SET cookie = ? WHERE id = ?")
            .bind("enc:v1:not-a-valid-ciphertext")
            .bind(broken.id)
            .execute(database.pool())
            .await
            .expect("corrupt cookie");
        sqlx::query("UPDATE sites SET updated_at = 1")
            .execute(database.pool())
            .await
            .expect("reset");
        let build_cookies = || {
            HashMap::from([
                ("healthy.example.com".to_owned(), "new-healthy".to_owned()),
                ("broken.example.com".to_owned(), "new-broken".to_owned()),
            ])
        };
        // HashMap 迭代顺序随机：重排到先处理正常站点，让失败发生在已经写入之后，
        // 从而真正验证事务回滚，而不只是尚未执行到写入。
        let mut cookies = build_cookies();
        while cookies.keys().next().map(String::as_str) != Some("healthy.example.com") {
            cookies = build_cookies();
        }
        assert!(matches!(
            repo.sync_cookies_by_domain(&cookies).await,
            Err(StorageError::Encryption(_))
        ));
        let healthy_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(healthy.id)
            .fetch_one(database.pool())
            .await
            .expect("healthy cookie");
        assert!(healthy_cookie.starts_with(CIPHERTEXT_PREFIX));
        assert_eq!(
            repo.get_by_id(healthy.id)
                .await
                .expect("get")
                .expect("exists")
                .cookie
                .as_deref(),
            Some("site-cookie-secret"),
            "healthy site change must be rolled back"
        );
        let broken_raw: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
            .bind(broken.id)
            .fetch_one(database.pool())
            .await
            .expect("broken cookie");
        assert_eq!(broken_raw, "enc:v1:not-a-valid-ciphertext");
        let healthy_updated_at: i64 =
            sqlx::query_scalar("SELECT updated_at FROM sites WHERE id = ?")
                .bind(healthy.id)
                .fetch_one(database.pool())
                .await
                .expect("updated_at");
        assert_eq!(
            healthy_updated_at, 1,
            "rolled back change must not refresh updated_at"
        );
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_keeps_domain_candidate_matching_semantics() {
        let (database, _dir) = test_database("site-sync-candidates").await;
        let repo = repo(&database);
        let parent = repo
            .create(&new_site("Parent", "parent.example.com"))
            .await
            .expect("parent");
        let www = repo
            .create(&new_site("Www", "www.alt.example"))
            .await
            .expect("www");
        let exact = repo
            .create(&new_site("Exact", "www.parent.example.com"))
            .await
            .expect("exact");
        let unrelated = repo
            .create(&new_site("Other", "other.test"))
            .await
            .expect("other");
        sqlx::query("UPDATE sites SET updated_at = 1")
            .execute(database.pool())
            .await
            .expect("reset");
        let cookies = HashMap::from([
            (
                "sub.parent.example.com".to_owned(),
                "parent-cookie".to_owned(),
            ),
            ("alt.example".to_owned(), "www-cookie".to_owned()),
            (
                "www.parent.example.com".to_owned(),
                "exact-cookie".to_owned(),
            ),
        ]);
        let mut changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
        changes.sort_by_key(|change| change.site_id);
        let mut expected = vec![
            CookieSyncChange {
                site_id: parent.id,
                domain: "parent.example.com".to_owned(),
                is_active: true,
            },
            CookieSyncChange {
                site_id: www.id,
                domain: "www.alt.example".to_owned(),
                is_active: true,
            },
            CookieSyncChange {
                site_id: exact.id,
                domain: "www.parent.example.com".to_owned(),
                is_active: true,
            },
        ];
        expected.sort_by_key(|change| change.site_id);
        assert_eq!(changes, expected);
        for (id, cookie) in [
            (parent.id, "parent-cookie"),
            (www.id, "www-cookie"),
            (exact.id, "exact-cookie"),
            (unrelated.id, "site-cookie-secret"),
        ] {
            let loaded = repo.get_by_id(id).await.expect("get").expect("exists");
            assert_eq!(loaded.cookie.as_deref(), Some(cookie));
            if id == unrelated.id {
                assert_eq!(loaded.updated_at, 1, "unmatched site must not be touched");
            }
        }
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_prefers_exact_domain_and_deduplicates_per_site() {
        let (database, _dir) = test_database("site-sync-exact-dedupe").await;
        let repo = repo(&database);
        let site = repo
            .create(&new_site("Exact", "example.com"))
            .await
            .expect("site");
        sqlx::query("CREATE TABLE cookie_update_count (value INTEGER NOT NULL)")
            .execute(database.pool())
            .await
            .expect("counter table");
        sqlx::query(
            "CREATE TRIGGER count_cookie_updates AFTER UPDATE OF cookie ON sites \
             BEGIN INSERT INTO cookie_update_count (value) VALUES (1); END",
        )
        .execute(database.pool())
        .await
        .expect("counter trigger");
        let build_cookies = || {
            HashMap::from([
                ("example.com".to_owned(), "A".to_owned()),
                ("www.news.example.com".to_owned(), "B".to_owned()),
            ])
        };
        for initial in ["A", "B", "C"] {
            for _ in 0..16 {
                assert!(
                    repo.set_cookie(site.id, initial, None)
                        .await
                        .expect("reset cookie")
                );
                sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
                    .bind(site.id)
                    .execute(database.pool())
                    .await
                    .expect("reset updated_at");
                sqlx::query("DELETE FROM cookie_update_count")
                    .execute(database.pool())
                    .await
                    .expect("reset update count");
                // 每轮重建 HashMap，刻意扰动随机迭代顺序。
                let cookies = build_cookies();
                let changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
                let updates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cookie_update_count")
                    .fetch_one(database.pool())
                    .await
                    .expect("update count");
                let loaded = repo.get_by_id(site.id).await.expect("get").expect("exists");
                assert_eq!(
                    loaded.cookie.as_deref(),
                    Some("A"),
                    "exact domain example.com must win over www.news.example.com"
                );
                if initial == "A" {
                    assert!(changes.is_empty(), "unchanged cookie must not be reported");
                    assert_eq!(loaded.updated_at, 1);
                    assert_eq!(updates, 0, "unchanged cookie must not be updated");
                } else {
                    assert_eq!(
                        changes,
                        [CookieSyncChange {
                            site_id: site.id,
                            domain: "example.com".to_owned(),
                            is_active: true,
                        }]
                    );
                    assert!(
                        loaded.updated_at > 1,
                        "changed cookie must refresh updated_at"
                    );
                    assert_eq!(updates, 1, "one site must be updated at most once");
                }
            }
        }
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_breaks_candidate_index_ties_by_input_domain_key() {
        let (database, _dir) = test_database("site-sync-tiebreak").await;
        let repo = repo(&database);
        let site = repo
            .create(&new_site("Tie", "example.com"))
            .await
            .expect("site");
        sqlx::query("CREATE TABLE cookie_update_count (value INTEGER NOT NULL)")
            .execute(database.pool())
            .await
            .expect("counter table");
        sqlx::query(
            "CREATE TRIGGER count_cookie_updates AFTER UPDATE OF cookie ON sites \
             BEGIN INSERT INTO cookie_update_count (value) VALUES (1); END",
        )
        .execute(database.pool())
        .await
        .expect("counter trigger");
        for _ in 0..16 {
            assert!(
                repo.set_cookie(site.id, "old-cookie", None)
                    .await
                    .expect("reset cookie")
            );
            sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
                .bind(site.id)
                .execute(database.pool())
                .await
                .expect("reset updated_at");
            sqlx::query("DELETE FROM cookie_update_count")
                .execute(database.pool())
                .await
                .expect("reset update count");
            let cookies = HashMap::from([
                ("b.example.com".to_owned(), "B".to_owned()),
                ("a.example.com".to_owned(), "A".to_owned()),
            ]);
            let changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
            let updates: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cookie_update_count")
                .fetch_one(database.pool())
                .await
                .expect("update count");
            assert_eq!(
                changes,
                [CookieSyncChange {
                    site_id: site.id,
                    domain: "example.com".to_owned(),
                    is_active: true,
                }]
            );
            assert_eq!(updates, 1, "tied inputs must produce a single update");
            let loaded = repo.get_by_id(site.id).await.expect("get").expect("exists");
            assert_eq!(
                loaded.cookie.as_deref(),
                Some("A"),
                "lexicographically smaller input key must win the tie"
            );
            assert!(loaded.updated_at > 1);
        }
        database.close().await;
    }

    #[tokio::test]
    async fn sync_cookie_prefers_candidate_index_over_input_domain_lexicographic_order() {
        let (database, _dir) = test_database("site-sync-index-priority").await;
        let repo = repo(&database);
        let site = repo
            .create(&new_site("Index", "example.com"))
            .await
            .expect("site");
        assert!(
            repo.set_cookie(site.id, "C", None)
                .await
                .expect("reset cookie")
        );
        let cookies = HashMap::from([
            ("a.example.com".to_owned(), "A".to_owned()),
            ("www.example.com".to_owned(), "W".to_owned()),
        ]);
        let changes = repo.sync_cookies_by_domain(&cookies).await.expect("sync");
        assert_eq!(
            changes,
            [CookieSyncChange {
                site_id: site.id,
                domain: "example.com".to_owned(),
                is_active: true,
            }]
        );
        let loaded = repo.get_by_id(site.id).await.expect("get").expect("exists");
        assert_eq!(
            loaded.cookie.as_deref(),
            Some("W"),
            "candidate index 1 must outrank index 2 even though a.example.com sorts first"
        );
        database.close().await;
    }

    #[tokio::test]
    async fn get_cookie_state_ignores_corrupted_unrelated_columns() {
        let (database, _dir) = test_database("site-cookie-state-light").await;
        let repo = repo(&database);
        let site = repo
            .create(&new_site("Light", "light.example.com"))
            .await
            .expect("site");
        sqlx::query(
            "UPDATE sites SET rss = 'enc:v1:bad', apikey = 'enc:v1:bad', \
             token = 'enc:v1:bad', note = 'enc:v1:bad' WHERE id = ?",
        )
        .bind(site.id)
        .execute(database.pool())
        .await
        .expect("corrupt unrelated columns");
        assert!(
            repo.get_by_id(site.id).await.is_err(),
            "full record must fail on unrelated corrupted credentials"
        );
        let state = repo
            .get_cookie_state(site.id)
            .await
            .expect("lightweight state")
            .expect("exists");
        assert_eq!(state.id, site.id);
        assert_eq!(state.domain, "light.example.com");
        assert_eq!(state.ua.as_deref(), Some("OmniPilot/0.1"));
        assert_eq!(state.cookie.as_deref(), Some("site-cookie-secret"));
        database.close().await;
    }

    #[tokio::test]
    async fn duplicate_domain_and_unsafe_url_are_rejected() {
        let (database, _dir) = test_database("site-constraints").await;
        let repo = repo(&database);
        repo.create(&new_site("A", "dup.example.com"))
            .await
            .expect("a");
        assert!(matches!(
            repo.create(&new_site("B", "DUP.example.com")).await,
            Err(StorageError::SiteDomainConflict(_))
        ));
        let mut unsafe_site = new_site("C", "c.example.com");
        unsafe_site.url = "https://c.example.com/?token=secret".to_owned();
        assert!(matches!(
            repo.create(&unsafe_site).await,
            Err(StorageError::InvalidData(_))
        ));
        database.close().await;
    }
}
