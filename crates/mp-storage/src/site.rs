use std::collections::HashMap;
use std::fmt;

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use serde_json::Value;
use sqlx::Row as _;
use sqlx::sqlite::{SqlitePool, SqliteRow};

use crate::clock::utc_now_text;
use crate::error::StorageError;
use crate::vault::CredentialVault;

const SITE_COLUMNS: &str = "id, name, domain, url, pri, rss, cookie, ua, apikey, token, proxy, \"filter\", render, \"public\", note, limit_interval, limit_count, limit_seconds, timeout, is_active, lst_mod_date, downloader";

// 凭据字段用「标志位 + 值」参数实现原子语义：None 保持、Some(None) 清空、
// Some(Some(v)) 写入。所有列都在同一条 UPDATE 内计算，不做读-改-写。
const UPDATE_SITE: &str = "UPDATE site SET \
    name = COALESCE(?, name), \
    domain = COALESCE(?, domain), \
    url = COALESCE(?, url), \
    pri = COALESCE(?, pri), \
    rss = CASE WHEN ? = 1 THEN ? ELSE rss END, \
    cookie = CASE WHEN ? = 1 THEN ? ELSE cookie END, \
    ua = CASE WHEN ? = 1 THEN ? ELSE ua END, \
    apikey = CASE WHEN ? = 1 THEN ? ELSE apikey END, \
    token = CASE WHEN ? = 1 THEN ? ELSE token END, \
    proxy = COALESCE(?, proxy), \
    \"filter\" = CASE WHEN ? = 1 THEN ? ELSE \"filter\" END, \
    render = COALESCE(?, render), \
    \"public\" = COALESCE(?, \"public\"), \
    note = CASE WHEN ? = 1 THEN ? ELSE note END, \
    limit_interval = CASE WHEN ? = 1 THEN ? ELSE limit_interval END, \
    limit_count = CASE WHEN ? = 1 THEN ? ELSE limit_count END, \
    limit_seconds = CASE WHEN ? = 1 THEN ? ELSE limit_seconds END, \
    timeout = COALESCE(?, timeout), \
    is_active = COALESCE(?, is_active), \
    downloader = CASE WHEN ? = 1 THEN ? ELSE downloader END \
    WHERE id = ?";

const REDACTED: &str = "[REDACTED]";

/// 将域名/站点地址归一化为小写域名键。
///
/// 去除首尾空白、`scheme://`、`//` 前缀、userinfo、路径/查询/片段、端口与
/// 末尾的点；输入为空或无法解析时返回空字符串，不会 panic。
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
        // 方括号包裹的 IPv6 字面量：保留括号内容并丢弃端口。
        rest.split(']').next().unwrap_or(rest)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    host.trim().trim_end_matches('.').trim().to_lowercase()
}

/// 站点配置记录。
///
/// `rss` / `cookie` / `apikey` / `token` 在 `Debug` 与序列化输出中一律脱敏：
/// 非空时输出 `"[REDACTED]"`，空值或 `None` 输出 `None` / `null`。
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
    pub pri: i64,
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
    /// 是否使用代理。
    pub proxy: bool,
    /// 站点过滤规则。
    pub filter: Option<String>,
    /// 是否需要浏览器渲染。
    pub render: bool,
    /// 是否公开站点。
    pub public: bool,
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
    /// 最近修改时间（UTC 文本）。
    pub lst_mod_date: Option<String>,
    /// 绑定的下载器名称。
    pub downloader: Option<String>,
}

impl SiteRecord {
    /// 是否配置了非空（去除空白后）的 RSS 地址。
    #[must_use]
    pub fn is_rss(&self) -> bool {
        self.rss
            .as_deref()
            .is_some_and(|rss| !rss.trim().is_empty())
    }

    /// 返回站点附加信息 JSON。
    #[must_use]
    pub fn note_json(&self) -> Option<&Value> {
        self.note.as_ref()
    }
}

/// 创建站点所需的字段集合（不含 `id` 与 `lst_mod_date`）。
///
/// `Debug` 输出会脱敏 `rss` / `cookie` / `apikey` / `token`。
#[derive(Clone)]
pub struct NewSite {
    /// 站点名称。
    pub name: String,
    /// 域名或站点地址，写入前会被归一化。
    pub domain: String,
    /// 站点访问地址。
    pub url: String,
    /// 搜索优先级，数值越小越靠前。
    pub pri: i64,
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
    /// 是否使用代理。
    pub proxy: bool,
    /// 站点过滤规则。
    pub filter: Option<String>,
    /// 是否需要浏览器渲染。
    pub render: bool,
    /// 是否公开站点。
    pub public: bool,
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
    /// 绑定的下载器名称。
    pub downloader: Option<String>,
}

/// 站点部分更新补丁。
///
/// 普通字段 `None` 表示保持原值。双 `Option` 字段：`None` 保持原值，
/// `Some(None)` 显式清空，`Some(Some(value))` 写入新值。`Debug` 输出会脱敏
/// `rss` / `cookie` / `apikey` / `token`。
#[derive(Clone, Default)]
pub struct SitePatch {
    /// 新站点名称。
    pub name: Option<String>,
    /// 新域名（写入前归一化）。
    pub domain: Option<String>,
    /// 新站点地址。
    pub url: Option<String>,
    /// 新优先级。
    pub pri: Option<i64>,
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
    /// 新代理标记。
    pub proxy: Option<bool>,
    /// 新过滤规则或显式清空。
    pub filter: Option<Option<String>>,
    /// 新渲染标记。
    pub render: Option<bool>,
    /// 新公开标记。
    pub public: Option<bool>,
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
    /// 新下载器或显式清空。
    pub downloader: Option<Option<String>>,
}

impl fmt::Debug for NewSite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NewSite")
            .field("name", &self.name)
            .field("domain", &self.domain)
            .field("url", &redact_sensitive_query(&self.url))
            .field("pri", &self.pri)
            .field("rss", &redact_option(&self.rss))
            .field("cookie", &redact_option(&self.cookie))
            .field("ua", &self.ua)
            .field("apikey", &redact_option(&self.apikey))
            .field("token", &redact_option(&self.token))
            .field("proxy", &self.proxy)
            .field("filter", &self.filter)
            .field("render", &self.render)
            .field("public", &self.public)
            .field("note", &self.note.as_ref().map(redact_note_value))
            .field("limit_interval", &self.limit_interval)
            .field("limit_count", &self.limit_count)
            .field("limit_seconds", &self.limit_seconds)
            .field("timeout", &self.timeout)
            .field("is_active", &self.is_active)
            .field("downloader", &self.downloader)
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
            .field("pri", &self.pri)
            .field("rss", &redact_patch(&self.rss))
            .field("cookie", &redact_patch(&self.cookie))
            .field("ua", &self.ua)
            .field("apikey", &redact_patch(&self.apikey))
            .field("token", &redact_patch(&self.token))
            .field("proxy", &self.proxy)
            .field("filter", &self.filter)
            .field("render", &self.render)
            .field("public", &self.public)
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
            .field("downloader", &self.downloader)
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
            .field("pri", &self.pri)
            .field("rss", &redact_option(&self.rss))
            .field("cookie", &redact_option(&self.cookie))
            .field("ua", &self.ua)
            .field("apikey", &redact_option(&self.apikey))
            .field("token", &redact_option(&self.token))
            .field("proxy", &self.proxy)
            .field("filter", &self.filter)
            .field("render", &self.render)
            .field("public", &self.public)
            .field("note", &self.note.as_ref().map(redact_note_value))
            .field("limit_interval", &self.limit_interval)
            .field("limit_count", &self.limit_count)
            .field("limit_seconds", &self.limit_seconds)
            .field("timeout", &self.timeout)
            .field("is_active", &self.is_active)
            .field("lst_mod_date", &self.lst_mod_date)
            .field("downloader", &self.downloader)
            .finish()
    }
}

impl Serialize for SiteRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("SiteRecord", 22)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("domain", &self.domain)?;
        state.serialize_field("url", &redact_sensitive_query(&self.url))?;
        state.serialize_field("pri", &self.pri)?;
        state.serialize_field("rss", &redact_option(&self.rss))?;
        state.serialize_field("cookie", &redact_option(&self.cookie))?;
        state.serialize_field("ua", &self.ua)?;
        state.serialize_field("apikey", &redact_option(&self.apikey))?;
        state.serialize_field("token", &redact_option(&self.token))?;
        state.serialize_field("proxy", &self.proxy)?;
        state.serialize_field("filter", &self.filter)?;
        state.serialize_field("render", &self.render)?;
        state.serialize_field("public", &self.public)?;
        state.serialize_field("note", &self.note.as_ref().map(redact_note_value))?;
        state.serialize_field("limit_interval", &self.limit_interval)?;
        state.serialize_field("limit_count", &self.limit_count)?;
        state.serialize_field("limit_seconds", &self.limit_seconds)?;
        state.serialize_field("timeout", &self.timeout)?;
        state.serialize_field("is_active", &self.is_active)?;
        state.serialize_field("lst_mod_date", &self.lst_mod_date)?;
        state.serialize_field("downloader", &self.downloader)?;
        state.end()
    }
}

fn redact_option(value: &Option<String>) -> Option<&'static str> {
    match value {
        Some(inner) if !inner.is_empty() => Some(REDACTED),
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

/// 将字符串中 query 的敏感参数值替换为 `[REDACTED]`，其余部分原样保留。
///
/// 参数键比较不区分大小写，并会先做百分号解码；`=` 也可以写成 `%3D` / `%3d`。
/// 非敏感参数值若自身还包含 query（嵌套 URL），会递归脱敏；没有 `?` 的字符串
/// 原样返回。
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
                output.push_str(REDACTED);
            }
            Some((key, separator, value)) => {
                if key.contains('?') {
                    // `=` 属于嵌套 query 而非本段参数，整段递归处理。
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

/// 按最早的 `=` 或 `%3D` / `%3d` 分隔符拆出 key、分隔符原文与 value。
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

/// 递归脱敏 JSON 中所有字符串（含对象键）里的敏感 query 参数。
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

/// 站点仓储，对应 `site` 表。
///
/// 凭据列 `rss` / `cookie` / `apikey` / `token` 在写入前由 [`CredentialVault`]
/// 透明加密（AAD 绑定 `site` 表、列名与自增 `row_id`），读取时透明解密；
/// 解密失败一律返回 [`StorageError::Encryption`]，不回退为明文。
#[derive(Debug, Clone)]
pub struct SiteRepo {
    pool: SqlitePool,
    vault: CredentialVault,
}

impl SiteRepo {
    /// 使用现有连接池与凭据加密器构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool, vault: CredentialVault) -> Self {
        Self { pool, vault }
    }

    /// [`Self::new`] 的别名，便于按“带 vault 构造”语义调用。
    #[must_use]
    pub fn with_vault(pool: SqlitePool, vault: CredentialVault) -> Self {
        Self::new(pool, vault)
    }

    /// 返回全部站点，按 `pri, id` 升序。
    pub async fn list_all(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM site ORDER BY pri, id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect()
    }

    /// 返回全部启用站点，按 `pri, id` 升序。
    pub async fn list_active(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE is_active = 1 ORDER BY pri, id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect()
    }

    /// 返回按 `pri, id` 升序的前 `limit` 个启用站点。
    ///
    /// 在 SQL 层使用 `LIMIT`，避免调用方（如搜索引擎）先解密整张表再截断。
    pub async fn list_active_limited(&self, limit: usize) -> Result<Vec<SiteRecord>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql =
            format!("SELECT {SITE_COLUMNS} FROM site WHERE is_active = 1 ORDER BY pri, id LIMIT ?");
        let rows = sqlx::query(&sql).bind(limit).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| site_from_row(row, &self.vault))
            .collect()
    }

    /// 返回全部 RSS 地址非空白的站点（不论是否启用），按 `pri, id` 升序。
    pub async fn list_rss(&self) -> Result<Vec<SiteRecord>, StorageError> {
        // `rss` 落盘为密文，不能再用 SQL `TRIM(rss)` 判断空白；先解密再按明文过滤。
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE rss IS NOT NULL ORDER BY pri, id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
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
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        match row.as_ref() {
            Some(row) => site_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 按域名查询站点；入参会先归一化为小写域名键。
    pub async fn get_by_domain(&self, domain: &str) -> Result<Option<SiteRecord>, StorageError> {
        let normalized = normalize_domain(domain);
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE domain = ?");
        let row = sqlx::query(&sql)
            .bind(&normalized)
            .fetch_optional(&self.pool)
            .await?;
        match row.as_ref() {
            Some(row) => site_from_row(row, &self.vault).map(Some),
            None => Ok(None),
        }
    }

    /// 创建站点：域名归一化、附加 JSON 序列化并写入当前 UTC 时间。
    ///
    /// 事务内先校验域名是否已存在，冲突返回 [`StorageError::SiteDomainConflict`]；
    /// 数据库唯一约束错误同样映射为该变体（并发写入的兜底）。
    pub async fn create(&self, site: &NewSite) -> Result<SiteRecord, StorageError> {
        validate_stored_site_url(&site.url)?;
        let domain = normalize_domain(&site.domain);
        let note_json = encode_optional_json(site.note.as_ref(), "note")?;
        let lst_mod_date = utc_now_text();
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let duplicate: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM site WHERE domain = ?)")
                .bind(&domain)
                .fetch_one(&mut *transaction)
                .await?;
        if duplicate != 0 {
            transaction.rollback().await?;
            return Err(StorageError::SiteDomainConflict(domain));
        }
        let result = sqlx::query(
            "INSERT INTO site (name, domain, url, pri, rss, cookie, ua, apikey, token, proxy, \
             \"filter\", render, \"public\", note, limit_interval, limit_count, limit_seconds, \
             timeout, is_active, lst_mod_date, downloader) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&site.name)
        .bind(&domain)
        .bind(&site.url)
        .bind(site.pri)
        .bind(None::<&str>)
        .bind(None::<&str>)
        .bind(&site.ua)
        .bind(None::<&str>)
        .bind(None::<&str>)
        .bind(site.proxy)
        .bind(&site.filter)
        .bind(site.render)
        .bind(site.public)
        .bind(None::<&str>)
        .bind(site.limit_interval)
        .bind(site.limit_count)
        .bind(site.limit_seconds)
        .bind(site.timeout)
        .bind(site.is_active)
        .bind(&lst_mod_date)
        .bind(&site.downloader)
        .execute(&mut *transaction)
        .await
        .map_err(|error| map_site_write_error(error, &domain))?;
        let row_id = result.last_insert_rowid();
        let rss = encrypt_optional(&self.vault, "rss", row_id, &site.rss)?;
        let cookie = encrypt_optional(&self.vault, "cookie", row_id, &site.cookie)?;
        let apikey = encrypt_optional(&self.vault, "apikey", row_id, &site.apikey)?;
        let token = encrypt_optional(&self.vault, "token", row_id, &site.token)?;
        let note_cipher = match note_json {
            Some(json) => Some(self.vault.encrypt_field("site", "note", row_id, &json)?),
            None => None,
        };
        sqlx::query(
            "UPDATE site SET rss = ?, cookie = ?, apikey = ?, token = ?, note = ? WHERE id = ?",
        )
        .bind(rss.as_deref())
        .bind(cookie.as_deref())
        .bind(apikey.as_deref())
        .bind(token.as_deref())
        .bind(note_cipher.as_deref())
        .bind(row_id)
        .execute(&mut *transaction)
        .await?;
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(row_id)
            .fetch_one(&mut *transaction)
            .await?;
        let created = site_from_row(&row, &self.vault)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新站点；站点不存在返回 `Ok(None)`。
    ///
    /// 所有字段在单条 `UPDATE` 内按当前数据库值计算：省略字段保持原值，
    /// `Some(None)` 清空，`Some(Some(value))` 写入；不会覆盖并发修改的其他字段。
    /// 修改域名时在事务内校验其是否已被其他站点占用，冲突返回
    /// [`StorageError::SiteDomainConflict`]；数据库唯一约束错误同样映射为该变体。
    pub async fn update(
        &self,
        id: i64,
        patch: &SitePatch,
    ) -> Result<Option<SiteRecord>, StorageError> {
        if let Some(url) = patch.url.as_deref() {
            validate_stored_site_url(url)?;
        }
        let domain = patch.domain.as_deref().map(normalize_domain);
        let note: Option<Option<String>> = match &patch.note {
            None => None,
            Some(None) => Some(None),
            Some(Some(value)) => Some(Some(serde_json::to_string(value).map_err(|error| {
                StorageError::InvalidData(format!("invalid note JSON: {error}"))
            })?)),
        };
        let rss_value = encrypt_patch_optional(&self.vault, "rss", id, &patch.rss)?;
        let cookie_value = encrypt_patch_optional(&self.vault, "cookie", id, &patch.cookie)?;
        let ua_value = patch.ua.as_ref().and_then(|value| value.as_deref());
        let apikey_value = encrypt_patch_optional(&self.vault, "apikey", id, &patch.apikey)?;
        let token_value = encrypt_patch_optional(&self.vault, "token", id, &patch.token)?;
        let filter_value = patch.filter.as_ref().and_then(|value| value.as_deref());
        let note_value = match note.as_ref() {
            Some(Some(json)) => Some(self.vault.encrypt_field("site", "note", id, json)?),
            Some(None) | None => None,
        };
        let limit_interval_value = patch.limit_interval.flatten();
        let limit_count_value = patch.limit_count.flatten();
        let limit_seconds_value = patch.limit_seconds.flatten();
        let downloader_value = patch.downloader.as_ref().and_then(|value| value.as_deref());

        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM site WHERE id = ?)")
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
        if exists == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        if let Some(domain) = &domain {
            let duplicate: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM site WHERE domain = ? AND id <> ?)",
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
        let result = sqlx::query(UPDATE_SITE)
            .bind(patch.name.as_deref())
            .bind(domain.as_deref())
            .bind(patch.url.as_deref())
            .bind(patch.pri)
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
            .bind(patch.proxy)
            .bind(patch.filter.is_some())
            .bind(filter_value)
            .bind(patch.render)
            .bind(patch.public)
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
            .bind(patch.downloader.is_some())
            .bind(downloader_value)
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
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE id = ?");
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

    /// 在单个事务内批量更新站点优先级；不存在的 ID 被忽略。
    pub async fn update_priorities(&self, updates: &[(i64, i64)]) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await?;
        for (id, pri) in updates {
            sqlx::query("UPDATE site SET pri = ? WHERE id = ?")
                .bind(pri)
                .bind(id)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// 更新站点 Cookie，并在提供 `ua` 时一并更新 User-Agent；返回站点是否存在。
    pub async fn set_cookie(
        &self,
        id: i64,
        cookie: &str,
        ua: Option<&str>,
    ) -> Result<bool, StorageError> {
        let encrypted_cookie = self.vault.encrypt_field("site", "cookie", id, cookie)?;
        let result = sqlx::query("UPDATE site SET cookie = ?, ua = COALESCE(?, ua) WHERE id = ?")
            .bind(&encrypted_cookie)
            .bind(ua)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 按主键删除站点，返回是否确实删除了记录。
    pub async fn delete(&self, id: i64) -> Result<bool, StorageError> {
        let result = sqlx::query("DELETE FROM site WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 清空全部站点并返回删除条数。
    pub async fn clear_all(&self) -> Result<u64, StorageError> {
        let result = sqlx::query("DELETE FROM site").execute(&self.pool).await?;
        Ok(result.rows_affected())
    }

    /// 在单个事务内按归一化域名批量写入 Cookie，返回实际更新的站点条数。
    ///
    /// 每个映射键先经 [`normalize_domain`] 归一化，优先精确匹配 `site.domain`；
    /// 若没有精确匹配，再依次去掉最左标签尝试父域（`a.b.example.com` →
    /// `b.example.com` → `example.com`，至少保留两级标签）。未匹配的域名与空
    /// 域名不计入返回值，且同一映射键只更新最先匹配到的一个站点。
    pub async fn sync_cookies_by_domain(
        &self,
        cookies: &HashMap<String, String>,
    ) -> Result<u64, StorageError> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut updated = 0_u64;
        for (domain, cookie) in cookies {
            let normalized = normalize_domain(domain);
            if normalized.is_empty() {
                continue;
            }
            for candidate in cookie_match_candidates(&normalized) {
                let row_id: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM site WHERE domain = ?")
                        .bind(&candidate)
                        .fetch_optional(&mut *transaction)
                        .await?;
                let Some(row_id) = row_id else {
                    continue;
                };
                let encrypted_cookie =
                    self.vault.encrypt_field("site", "cookie", row_id, cookie)?;
                let result = sqlx::query("UPDATE site SET cookie = ? WHERE id = ?")
                    .bind(&encrypted_cookie)
                    .bind(row_id)
                    .execute(&mut *transaction)
                    .await?;
                if result.rows_affected() > 0 {
                    updated = updated.saturating_add(result.rows_affected());
                    break;
                }
            }
        }
        transaction.commit().await?;
        Ok(updated)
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
            .encrypt_field("site", column, row_id, plaintext)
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
            .encrypt_field("site", column, row_id, plaintext)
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
        Some(ciphertext) => vault
            .decrypt_field("site", column, row_id, &ciphertext)
            .map(Some),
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
        pri: row.try_get("pri")?,
        rss: decrypt_optional(vault, "rss", id, row.try_get("rss")?)?,
        cookie: decrypt_optional(vault, "cookie", id, row.try_get("cookie")?)?,
        ua: row.try_get("ua")?,
        apikey: decrypt_optional(vault, "apikey", id, row.try_get("apikey")?)?,
        token: decrypt_optional(vault, "token", id, row.try_get("token")?)?,
        proxy: row.try_get("proxy")?,
        filter: row.try_get("filter")?,
        render: row.try_get("render")?,
        public: row.try_get("public")?,
        note: decode_optional_json(note_raw, "note")?,
        limit_interval: row.try_get("limit_interval")?,
        limit_count: row.try_get("limit_count")?,
        limit_seconds: row.try_get("limit_seconds")?,
        timeout: row.try_get("timeout")?,
        is_active: row.try_get("is_active")?,
        lst_mod_date: row.try_get("lst_mod_date")?,
        downloader: row.try_get("downloader")?,
    })
}

fn encode_optional_json(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<String>, StorageError> {
    value
        .map(|value| {
            serde_json::to_string(value).map_err(|error| {
                StorageError::InvalidData(format!("invalid {field} JSON: {error}"))
            })
        })
        .transpose()
}

fn decode_optional_json(raw: Option<String>, field: &str) -> Result<Option<Value>, StorageError> {
    raw.map(|text| {
        serde_json::from_str(&text)
            .map_err(|error| StorageError::InvalidData(format!("invalid {field} JSON: {error}")))
    })
    .transpose()
}

/// 返回按「自身 → 逐级父域」排列的域名候选，至少保留两级标签。
///
/// 例如 `a.b.example.com` → `["a.b.example.com", "b.example.com", "example.com"]`。
/// CookieCloud 同步时的站点域名匹配候选（精确优先，兼容 www./裸域双向归一）。
///
/// 对每个父域候选先保留原值，再追加其 `www.` 变体（已有 `www.` 前缀则追加裸域），
/// 并去重；确保同一父域下精确站点优先于其 `www.` 对应站点。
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
        NewSite, SitePatch, SiteRepo, cookie_match_candidates, domain_candidates, normalize_domain,
        redact_sensitive_query,
    };
    use crate::database::Database;
    use crate::error::StorageError;
    use crate::test_support::{temp_dir, test_database};
    use crate::vault::CredentialVault;

    const RSS_URL: &str = "https://rss-secret.example.com/feed.xml";
    const COOKIE_VALUE: &str = "session=site-cookie-secret";
    const APIKEY_VALUE: &str = "site-apikey-secret";
    const TOKEN_VALUE: &str = "site-token-secret";

    fn test_vault() -> CredentialVault {
        CredentialVault::from_master_key(&[0x5A; 32]).expect("test vault builds")
    }

    fn new_site(name: &str, domain: &str) -> NewSite {
        NewSite {
            name: name.to_owned(),
            domain: domain.to_owned(),
            url: format!("https://{name}.example.com/"),
            pri: 10,
            rss: Some(RSS_URL.to_owned()),
            cookie: Some(COOKIE_VALUE.to_owned()),
            ua: Some("TestAgent/1.0".to_owned()),
            apikey: Some(APIKEY_VALUE.to_owned()),
            token: Some(TOKEN_VALUE.to_owned()),
            proxy: false,
            filter: Some("filter-rule".to_owned()),
            render: false,
            public: true,
            note: Some(json!({"schema": "nexusphp"})),
            limit_interval: Some(60),
            limit_count: Some(5),
            limit_seconds: Some(2),
            timeout: 15,
            is_active: true,
            downloader: Some("qbittorrent".to_owned()),
        }
    }

    #[test]
    fn normalize_domain_strips_scheme_path_port_and_case() {
        assert_eq!(
            normalize_domain("  HTTPS://Example.COM:8443/Path?q=1#frag  "),
            "example.com"
        );
        assert_eq!(normalize_domain("example.com."), "example.com");
        assert_eq!(normalize_domain("Example.COM.:8080"), "example.com");
        assert_eq!(
            normalize_domain("http://user:password@sub.example.com:80/a/b"),
            "sub.example.com"
        );
        assert_eq!(normalize_domain("//example.com/a"), "example.com");
        assert_eq!(normalize_domain("example.com:443"), "example.com");
        assert_eq!(normalize_domain(""), "");
        assert_eq!(normalize_domain("   "), "");
        assert_eq!(normalize_domain("https://"), "");
    }

    #[tokio::test]
    async fn create_get_list_update_delete_and_clear_round_trip() {
        let (database, _dir) = test_database("site-crud").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        assert!(repo.list_all().await.expect("list works").is_empty());
        assert!(repo.list_active().await.expect("list works").is_empty());
        assert!(repo.list_rss().await.expect("list works").is_empty());

        let created = repo
            .create(&new_site("alpha", "HTTPS://Alpha.Example.COM:443/path"))
            .await
            .expect("site is created");
        assert_eq!(created.domain, "alpha.example.com");
        assert_eq!(created.name, "alpha");
        assert_eq!(created.url, "https://alpha.example.com/");
        assert_eq!(created.pri, 10);
        assert!(!created.proxy);
        assert!(created.public);
        assert!(!created.render);
        assert!(created.is_active);
        assert_eq!(created.timeout, 15);
        assert_eq!(created.limit_interval, Some(60));
        assert_eq!(created.limit_count, Some(5));
        assert_eq!(created.limit_seconds, Some(2));
        assert_eq!(created.filter.as_deref(), Some("filter-rule"));
        assert_eq!(created.downloader.as_deref(), Some("qbittorrent"));
        assert_eq!(created.ua.as_deref(), Some("TestAgent/1.0"));
        assert_eq!(created.cookie.as_deref(), Some(COOKIE_VALUE));
        assert_eq!(created.apikey.as_deref(), Some(APIKEY_VALUE));
        assert_eq!(created.token.as_deref(), Some(TOKEN_VALUE));
        assert_eq!(created.rss.as_deref(), Some(RSS_URL));
        assert_eq!(created.note, Some(json!({"schema": "nexusphp"})));
        assert_eq!(created.note_json(), Some(&json!({"schema": "nexusphp"})));
        assert!(created.is_rss());
        let stamp = created
            .lst_mod_date
            .as_deref()
            .expect("creation timestamp is set");
        assert_eq!(stamp.len(), 19, "timestamp must be YYYY-MM-DD HH:MM:SS");

        let by_id = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(by_id, created);
        let by_domain = repo
            .get_by_domain("https://ALPHA.example.com:8443/ignored?x=1")
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(by_domain.id, created.id);
        assert!(
            repo.get_by_domain("missing.example.com")
                .await
                .expect("lookup works")
                .is_none()
        );
        assert!(repo.get_by_id(9_999).await.expect("lookup works").is_none());

        let second = repo
            .create(&new_site("beta", "beta.example.com"))
            .await
            .expect("site is created");
        let all = repo.list_all().await.expect("list works");
        assert_eq!(
            all.iter().map(|site| site.id).collect::<Vec<_>>(),
            [created.id, second.id]
        );

        let deactivated = repo
            .update(
                second.id,
                &SitePatch {
                    is_active: Some(false),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works")
            .expect("site exists");
        assert!(!deactivated.is_active);
        let active = repo.list_active().await.expect("list works");
        assert_eq!(
            active.iter().map(|site| site.id).collect::<Vec<_>>(),
            [created.id]
        );

        assert!(repo.delete(created.id).await.expect("delete works"));
        assert!(!repo.delete(created.id).await.expect("delete works"));
        assert!(
            repo.get_by_id(created.id)
                .await
                .expect("lookup works")
                .is_none()
        );
        assert_eq!(repo.clear_all().await.expect("clear works"), 1);
        assert!(repo.list_all().await.expect("list works").is_empty());
        assert_eq!(repo.clear_all().await.expect("clear works"), 0);
        database.close().await;
    }

    #[tokio::test]
    async fn update_keeps_clears_and_sets_credentials_atomically() {
        let (database, _dir) = test_database("site-update").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let created = repo
            .create(&new_site("alpha", "alpha.example.com"))
            .await
            .expect("site is created");

        let renamed = repo
            .update(
                created.id,
                &SitePatch {
                    name: Some("alpha-renamed".to_owned()),
                    pri: Some(3),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works")
            .expect("site exists");
        assert_eq!(renamed.name, "alpha-renamed");
        assert_eq!(renamed.pri, 3);
        assert_eq!(renamed.cookie, created.cookie);
        assert_eq!(renamed.apikey, created.apikey);
        assert_eq!(renamed.token, created.token);
        assert_eq!(renamed.rss, created.rss);
        assert_eq!(renamed.ua, created.ua);
        assert_eq!(renamed.filter, created.filter);
        assert_eq!(renamed.note, created.note);
        assert_eq!(renamed.limit_interval, created.limit_interval);
        assert_eq!(renamed.limit_count, created.limit_count);
        assert_eq!(renamed.limit_seconds, created.limit_seconds);
        assert_eq!(renamed.timeout, created.timeout);
        assert_eq!(renamed.is_active, created.is_active);
        assert_eq!(renamed.downloader, created.downloader);

        let replaced = repo
            .update(
                created.id,
                &SitePatch {
                    domain: Some("https://Beta.Example.COM:443/x".to_owned()),
                    url: Some("https://beta.example.com/".to_owned()),
                    cookie: Some(Some("cookie-replaced".to_owned())),
                    apikey: Some(Some("apikey-replaced".to_owned())),
                    token: Some(Some("token-replaced".to_owned())),
                    rss: Some(Some("https://beta.example.com/rss.xml".to_owned())),
                    ua: Some(Some("ReplacedAgent/2.0".to_owned())),
                    filter: Some(None),
                    note: Some(Some(json!({"schema": "rss"}))),
                    limit_interval: Some(Some(30)),
                    limit_count: Some(Some(9)),
                    limit_seconds: Some(Some(4)),
                    proxy: Some(true),
                    render: Some(true),
                    public: Some(false),
                    timeout: Some(30),
                    is_active: Some(false),
                    downloader: Some(None),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works")
            .expect("site exists");
        assert_eq!(replaced.domain, "beta.example.com");
        assert_eq!(replaced.url, "https://beta.example.com/");
        assert_eq!(replaced.cookie.as_deref(), Some("cookie-replaced"));
        assert_eq!(replaced.apikey.as_deref(), Some("apikey-replaced"));
        assert_eq!(replaced.token.as_deref(), Some("token-replaced"));
        assert_eq!(
            replaced.rss.as_deref(),
            Some("https://beta.example.com/rss.xml")
        );
        assert_eq!(replaced.ua.as_deref(), Some("ReplacedAgent/2.0"));
        assert_eq!(replaced.filter, None);
        assert_eq!(replaced.note, Some(json!({"schema": "rss"})));
        assert_eq!(replaced.limit_interval, Some(30));
        assert_eq!(replaced.limit_count, Some(9));
        assert_eq!(replaced.limit_seconds, Some(4));
        assert!(replaced.proxy);
        assert!(replaced.render);
        assert!(!replaced.public);
        assert_eq!(replaced.timeout, 30);
        assert!(!replaced.is_active);
        assert_eq!(replaced.downloader, None);
        assert_eq!(replaced.name, "alpha-renamed");
        assert_eq!(replaced.pri, 3);

        let cleared = repo
            .update(
                created.id,
                &SitePatch {
                    cookie: Some(None),
                    apikey: Some(None),
                    token: Some(None),
                    rss: Some(None),
                    ua: Some(None),
                    note: Some(None),
                    limit_interval: Some(None),
                    limit_count: Some(None),
                    limit_seconds: Some(None),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works")
            .expect("site exists");
        assert_eq!(cleared.cookie, None);
        assert_eq!(cleared.apikey, None);
        assert_eq!(cleared.token, None);
        assert_eq!(cleared.rss, None);
        assert_eq!(cleared.ua, None);
        assert_eq!(cleared.note, None);
        assert_eq!(cleared.limit_interval, None);
        assert_eq!(cleared.limit_count, None);
        assert_eq!(cleared.limit_seconds, None);
        assert_eq!(cleared.name, "alpha-renamed");
        assert_eq!(cleared.domain, "beta.example.com");
        assert!(!cleared.is_rss());

        let missing = repo
            .update(
                9_999,
                &SitePatch {
                    name: Some("nobody".to_owned()),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works");
        assert!(missing.is_none());
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_updates_do_not_lose_credentials_or_fields() {
        let dir = temp_dir("site-concurrent-update");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let created = repo
            .create(&new_site("alpha", "alpha.example.com"))
            .await
            .expect("site is created");

        let cookie_patch = SitePatch {
            cookie: Some(Some("cookie-from-concurrent-update".to_owned())),
            ..SitePatch::default()
        };
        let profile_patch = SitePatch {
            name: Some("alpha-renamed".to_owned()),
            pri: Some(1),
            ua: Some(Some("ConcurrentAgent/1.0".to_owned())),
            ..SitePatch::default()
        };
        let (cookie_result, profile_result) = tokio::join!(
            repo.update(created.id, &cookie_patch),
            repo.update(created.id, &profile_patch)
        );
        cookie_result
            .expect("cookie update succeeds")
            .expect("site exists");
        profile_result
            .expect("profile update succeeds")
            .expect("site exists");

        let final_site = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(
            final_site.cookie.as_deref(),
            Some("cookie-from-concurrent-update")
        );
        assert_eq!(final_site.name, "alpha-renamed");
        assert_eq!(final_site.pri, 1);
        assert_eq!(final_site.ua.as_deref(), Some("ConcurrentAgent/1.0"));
        assert_eq!(final_site.apikey, created.apikey);
        assert_eq!(final_site.token, created.token);
        assert_eq!(final_site.rss, created.rss);
        database.close().await;
    }

    #[tokio::test]
    async fn update_priorities_reorders_sites_and_ignores_unknown_ids() {
        let (database, _dir) = test_database("site-priorities").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let first = repo
            .create(&new_site("first", "first.example.com"))
            .await
            .expect("site is created");
        let second = repo
            .create(&new_site("second", "second.example.com"))
            .await
            .expect("site is created");
        let third = repo
            .create(&new_site("third", "third.example.com"))
            .await
            .expect("site is created");
        assert_eq!(
            repo.list_all()
                .await
                .expect("list works")
                .iter()
                .map(|site| site.id)
                .collect::<Vec<_>>(),
            [first.id, second.id, third.id]
        );

        repo.update_priorities(&[(third.id, 1), (first.id, 2), (second.id, 3), (9_999, 0)])
            .await
            .expect("priorities update succeeds");
        let all = repo.list_all().await.expect("list works");
        assert_eq!(
            all.iter().map(|site| site.id).collect::<Vec<_>>(),
            [third.id, first.id, second.id]
        );
        assert_eq!(
            all.iter().map(|site| site.pri).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        let active = repo.list_active().await.expect("list works");
        assert_eq!(
            active.iter().map(|site| site.id).collect::<Vec<_>>(),
            [third.id, first.id, second.id]
        );

        repo.update_priorities(&[])
            .await
            .expect("empty update works");
        repo.update_priorities(&[(second.id, 0)])
            .await
            .expect("priorities update succeeds");
        let reordered = repo.list_all().await.expect("list works");
        assert_eq!(
            reordered.iter().map(|site| site.id).collect::<Vec<_>>(),
            [second.id, third.id, first.id]
        );
        database.close().await;
    }

    #[tokio::test]
    async fn list_rss_returns_only_sites_with_non_blank_rss() {
        let (database, _dir) = test_database("site-rss").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let with_rss = repo
            .create(&new_site("with-rss", "with-rss.example.com"))
            .await
            .expect("site is created");
        let mut without_rss = new_site("without-rss", "without-rss.example.com");
        without_rss.rss = None;
        let without_rss = repo.create(&without_rss).await.expect("site is created");
        let mut blank_rss = new_site("blank-rss", "blank-rss.example.com");
        blank_rss.rss = Some("   ".to_owned());
        let blank_rss = repo.create(&blank_rss).await.expect("site is created");

        let listed = repo.list_rss().await.expect("list works");
        assert_eq!(
            listed.iter().map(|site| site.id).collect::<Vec<_>>(),
            [with_rss.id]
        );
        assert!(!without_rss.is_rss());
        assert!(!blank_rss.is_rss());
        assert!(with_rss.is_rss());
        database.close().await;
    }

    #[tokio::test]
    async fn set_cookie_updates_ua_only_when_provided_and_sync_normalizes_domains() {
        let (database, _dir) = test_database("site-cookie").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let created = repo
            .create(&new_site("alpha", "alpha.example.com"))
            .await
            .expect("site is created");

        assert!(
            repo.set_cookie(created.id, "cookie-one", Some("Agent/2.0"))
                .await
                .expect("cookie update works")
        );
        let updated = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(updated.cookie.as_deref(), Some("cookie-one"));
        assert_eq!(updated.ua.as_deref(), Some("Agent/2.0"));

        assert!(
            repo.set_cookie(created.id, "cookie-two", None)
                .await
                .expect("cookie update works")
        );
        let updated = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(updated.cookie.as_deref(), Some("cookie-two"));
        assert_eq!(updated.ua.as_deref(), Some("Agent/2.0"));
        assert!(
            !repo
                .set_cookie(9_999, "cookie-missing", None)
                .await
                .expect("cookie update works")
        );

        let mut cookies = HashMap::new();
        cookies.insert(
            "HTTPS://Alpha.Example.COM:443/login".to_owned(),
            "cookie-three".to_owned(),
        );
        cookies.insert(
            "unknown.example.com".to_owned(),
            "ignored-cookie".to_owned(),
        );
        cookies.insert("   ".to_owned(), "ignored-empty-domain".to_owned());
        assert_eq!(
            repo.sync_cookies_by_domain(&cookies)
                .await
                .expect("sync works"),
            1
        );
        let updated = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(updated.cookie.as_deref(), Some("cookie-three"));
        assert_eq!(updated.ua.as_deref(), Some("Agent/2.0"));
        assert_eq!(
            repo.sync_cookies_by_domain(&HashMap::new())
                .await
                .expect("sync works"),
            0
        );
        database.close().await;
    }

    #[tokio::test]
    async fn debug_and_serialize_redact_credentials_without_leaking_raw_values() {
        let (database, _dir) = test_database("site-redaction").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let created = repo
            .create(&new_site("alpha", "alpha.example.com"))
            .await
            .expect("site is created");

        let rendered = format!("{created:?}");
        assert!(rendered.contains("[REDACTED]"));
        for raw in [RSS_URL, COOKIE_VALUE, APIKEY_VALUE, TOKEN_VALUE] {
            assert!(!rendered.contains(raw), "debug leaked {raw}");
        }
        let encoded = serde_json::to_value(&created).expect("site serializes");
        assert_eq!(encoded["rss"], "[REDACTED]");
        assert_eq!(encoded["cookie"], "[REDACTED]");
        assert_eq!(encoded["apikey"], "[REDACTED]");
        assert_eq!(encoded["token"], "[REDACTED]");
        assert_eq!(encoded["name"], "alpha");
        assert_eq!(encoded["ua"], "TestAgent/1.0");
        let text = serde_json::to_string(&created).expect("site serializes");
        for raw in [RSS_URL, COOKIE_VALUE, APIKEY_VALUE, TOKEN_VALUE] {
            assert!(!text.contains(raw), "serialized output leaked {raw}");
        }

        let cleared = repo
            .update(
                created.id,
                &SitePatch {
                    rss: Some(None),
                    cookie: Some(None),
                    apikey: Some(None),
                    token: Some(None),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works")
            .expect("site exists");
        let encoded = serde_json::to_value(&cleared).expect("site serializes");
        for field in ["rss", "cookie", "apikey", "token"] {
            assert!(encoded[field].is_null(), "{field} must serialize as null");
        }
        let rendered_cleared = format!("{cleared:?}");
        assert!(!rendered_cleared.contains("[REDACTED]"));
        assert!(!rendered_cleared.contains(RSS_URL));

        let new_site = new_site("alpha", "alpha.example.com");
        let rendered_new = format!("{new_site:?}");
        assert!(rendered_new.contains("[REDACTED]"));
        for raw in [RSS_URL, COOKIE_VALUE, APIKEY_VALUE, TOKEN_VALUE] {
            assert!(!rendered_new.contains(raw), "NewSite debug leaked {raw}");
        }

        let patch = SitePatch {
            rss: Some(Some("https://patch-rss-secret.example.com/feed".to_owned())),
            cookie: Some(Some("patch-cookie-secret".to_owned())),
            apikey: Some(Some("patch-apikey-secret".to_owned())),
            token: Some(Some("patch-token-secret".to_owned())),
            ..SitePatch::default()
        };
        let rendered_patch = format!("{patch:?}");
        assert!(rendered_patch.contains("[REDACTED]"));
        for raw in [
            "patch-rss-secret",
            "patch-cookie-secret",
            "patch-apikey-secret",
            "patch-token-secret",
        ] {
            assert!(
                !rendered_patch.contains(raw),
                "SitePatch debug leaked {raw}"
            );
        }
        database.close().await;
    }

    #[tokio::test]
    async fn create_rejects_duplicate_normalized_domains() {
        let (database, _dir) = test_database("site-domain-unique-create").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let created = repo
            .create(&new_site("alpha", "alpha.example.com"))
            .await
            .expect("site is created");

        for domain in [
            "alpha.example.com",
            "HTTPS://Alpha.Example.COM:443/path",
            "  alpha.example.com.  ",
        ] {
            let error = repo
                .create(&new_site("other", domain))
                .await
                .expect_err("duplicate domain must conflict");
            assert!(
                matches!(error, StorageError::SiteDomainConflict(ref value) if value == "alpha.example.com"),
                "unexpected error for {domain}: {error:?}"
            );
        }

        let all = repo.list_all().await.expect("list works");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, created.id);
        database.close().await;
    }

    #[tokio::test]
    async fn concurrent_creates_of_same_domain_yield_one_conflict() {
        let dir = temp_dir("site-domain-unique-concurrent");
        let db_path = dir.path().join("omnipilot.db");
        let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let first_repo = repo.clone();
        let second_repo = repo.clone();
        let first = new_site("first", "race.example.com");
        let second = new_site("second", "race.example.com");
        let (first_result, second_result) =
            tokio::join!(first_repo.create(&first), second_repo.create(&second));
        let outcomes = [first_result, second_result];
        let created = outcomes.iter().filter(|result| result.is_ok()).count();
        let conflicts = outcomes
            .iter()
            .filter(|result| matches!(result, Err(StorageError::SiteDomainConflict(_))))
            .count();
        assert_eq!(created, 1, "exactly one create wins");
        assert_eq!(conflicts, 1, "the losing create reports a domain conflict");
        assert_eq!(repo.list_all().await.expect("list works").len(), 1);
        database.close().await;
    }

    #[tokio::test]
    async fn update_rejects_domain_owned_by_another_site() {
        let (database, _dir) = test_database("site-domain-unique-update").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let first = repo
            .create(&new_site("first", "first.example.com"))
            .await
            .expect("site is created");
        let second = repo
            .create(&new_site("second", "second.example.com"))
            .await
            .expect("site is created");

        let error = repo
            .update(
                second.id,
                &SitePatch {
                    domain: Some("HTTPS://First.Example.COM:443/x".to_owned()),
                    name: Some("renamed".to_owned()),
                    ..SitePatch::default()
                },
            )
            .await
            .expect_err("duplicate domain must conflict");
        assert!(
            matches!(error, StorageError::SiteDomainConflict(ref value) if value == "first.example.com"),
            "unexpected error: {error:?}"
        );
        let unchanged = repo
            .get_by_id(second.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(unchanged.domain, "second.example.com");
        assert_eq!(unchanged.name, "second");

        let saved = repo
            .update(
                second.id,
                &SitePatch {
                    domain: Some("SECOND.example.com.".to_owned()),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("self domain update works")
            .expect("site exists");
        assert_eq!(saved.domain, "second.example.com");

        let missing = repo
            .update(
                9_999,
                &SitePatch {
                    domain: Some("first.example.com".to_owned()),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works");
        assert!(missing.is_none());

        assert_eq!(first.domain, "first.example.com");
        assert_eq!(repo.list_all().await.expect("list works").len(), 2);
        database.close().await;
    }

    #[tokio::test]
    async fn url_and_note_query_credentials_are_redacted_in_debug_and_serialize() {
        let (database, _dir) = test_database("site-query-redaction").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let mut site = new_site("alpha", "alpha.example.com");
        site.url = "https://x.example/path".to_owned();
        site.note = Some(json!({
            "schema": "nexusphp",
            "search_path": "/torrents.php?passkey=abc&a=1",
            "nested": {
                "paths": [
                    "https://x.example/rss?token=token-value&page=2",
                    "https://x.example/plain?page=3"
                ]
            },
            "count": 7,
            "flag": true,
            "nothing": null
        }));
        let created = repo.create(&site).await.expect("site is created");

        let encoded = serde_json::to_value(&created).expect("site serializes");
        assert_eq!(encoded["url"], "https://x.example/path");
        assert_eq!(
            encoded["note"]["search_path"],
            "/torrents.php?passkey=[REDACTED]&a=1"
        );
        assert_eq!(
            encoded["note"]["nested"]["paths"][0],
            "https://x.example/rss?token=[REDACTED]&page=2"
        );
        assert_eq!(
            encoded["note"]["nested"]["paths"][1],
            "https://x.example/plain?page=3"
        );
        assert_eq!(encoded["note"]["schema"], "nexusphp");
        assert_eq!(encoded["note"]["count"], 7);
        assert_eq!(encoded["note"]["flag"], true);
        assert!(encoded["note"]["nothing"].is_null());

        let rendered = format!("{created:?}");
        assert!(rendered.contains("passkey=[REDACTED]&a=1"));
        assert!(rendered.contains("token=[REDACTED]&page=2"));
        assert!(!rendered.contains("passkey=abc"));
        assert!(!rendered.contains("token-value"));

        let rendered_new = format!("{site:?}");
        assert!(rendered_new.contains("passkey=[REDACTED]&a=1"));
        assert!(rendered_new.contains("token=[REDACTED]&page=2"));
        assert!(!rendered_new.contains("passkey=abc"));
        assert!(!rendered_new.contains("token-value"));

        let patch = SitePatch {
            url: Some("https://x.example/rss?passkey=abc&a=1".to_owned()),
            note: Some(Some(json!({
                "search_path": "/x?access_token=patch-access-token&b=2"
            }))),
            ..SitePatch::default()
        };
        let rendered_patch = format!("{patch:?}");
        assert!(rendered_patch.contains("passkey=[REDACTED]&a=1"));
        assert!(rendered_patch.contains("access_token=[REDACTED]&b=2"));
        assert!(!rendered_patch.contains("passkey=abc"));
        assert!(!rendered_patch.contains("patch-access-token"));
        database.close().await;
    }

    #[test]
    fn sensitive_query_keys_cover_contract_list_and_case_variants() {
        use super::SENSITIVE_QUERY_KEYS;

        assert_eq!(SENSITIVE_QUERY_KEYS.len(), 9);
        let mut url = String::from("https://x.example/rss?");
        let mut expected = String::from("https://x.example/rss?");
        for (index, key) in SENSITIVE_QUERY_KEYS.iter().enumerate() {
            if index > 0 {
                url.push('&');
                expected.push('&');
            }
            url.push_str(&format!("{key}=leak-{index}"));
            expected.push_str(&format!("{key}=[REDACTED]"));
        }
        url.push_str("&a=1");
        expected.push_str("&a=1");
        let redacted = redact_sensitive_query(&url);
        assert_eq!(redacted, expected);
        for index in 0..SENSITIVE_QUERY_KEYS.len() {
            assert!(
                !redacted.contains(&format!("leak-{index}")),
                "sensitive value {index} was not redacted"
            );
        }
        assert!(redacted.contains("a=1"));
        assert_eq!(
            redact_sensitive_query("https://x.example/rss?PassKey=abc&a=1"),
            "https://x.example/rss?PassKey=[REDACTED]&a=1"
        );
        assert_eq!(
            redact_sensitive_query("https://x.example/rss?%70asskey=abc&a=1"),
            "https://x.example/rss?%70asskey=[REDACTED]&a=1"
        );
        assert_eq!(
            redact_sensitive_query("https://x.example/rss?a=1&b=2#frag"),
            "https://x.example/rss?a=1&b=2#frag"
        );
        assert_eq!(redact_sensitive_query("/plain/path"), "/plain/path");
        assert_eq!(
            redact_sensitive_query("https://x.example/rss?passkey%3Dabc&a=1"),
            "https://x.example/rss?passkey%3D[REDACTED]&a=1"
        );
        assert_eq!(
            redact_sensitive_query("https://x.example/rss?passkey%3dabc&a=1"),
            "https://x.example/rss?passkey%3d[REDACTED]&a=1"
        );
        assert_eq!(
            redact_sensitive_query(
                "https://x.example/rss?redirect=https://y.example/rss?passkey=abc&a=1"
            ),
            "https://x.example/rss?redirect=https://y.example/rss?passkey=[REDACTED]&a=1"
        );
        assert_eq!(
            redact_sensitive_query("https://x.example/rss?https://y.example/rss?passkey=abc&a=1"),
            "https://x.example/rss?https://y.example/rss?passkey=[REDACTED]&a=1"
        );
    }

    #[tokio::test]
    async fn sync_cookies_prefers_exact_domain_and_falls_back_to_parent_domains() {
        let (database, _dir) = test_database("site-cookie-parent").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let mut exact_new = new_site("exact", "alpha.example.com");
        exact_new.cookie = Some("initial-exact".to_owned());
        let exact = repo.create(&exact_new).await.expect("site is created");
        let mut parent_new = new_site("parent", "example.com");
        parent_new.cookie = Some("initial-parent".to_owned());
        let parent = repo.create(&parent_new).await.expect("site is created");
        let mut middle_new = new_site("middle", "b.example.com");
        middle_new.cookie = Some("initial-middle".to_owned());
        let middle = repo.create(&middle_new).await.expect("site is created");

        let mut cookies = HashMap::new();
        cookies.insert(
            "HTTPS://Alpha.Example.COM:443/path".to_owned(),
            "exact-cookie".to_owned(),
        );
        assert_eq!(
            repo.sync_cookies_by_domain(&cookies)
                .await
                .expect("sync works"),
            1
        );
        let exact_site = repo
            .get_by_id(exact.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(exact_site.cookie.as_deref(), Some("exact-cookie"));
        let parent_site = repo
            .get_by_id(parent.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(
            parent_site.cookie.as_deref(),
            Some("initial-parent"),
            "exact match must win over the parent site"
        );
        let middle_site = repo
            .get_by_id(middle.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(middle_site.cookie.as_deref(), Some("initial-middle"));

        let mut cookies = HashMap::new();
        cookies.insert(
            "sub.alpha.example.com".to_owned(),
            "child-of-exact".to_owned(),
        );
        assert_eq!(
            repo.sync_cookies_by_domain(&cookies)
                .await
                .expect("sync works"),
            1
        );
        let exact_site = repo
            .get_by_id(exact.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(exact_site.cookie.as_deref(), Some("child-of-exact"));

        let mut cookies = HashMap::new();
        cookies.insert("x.b.example.com".to_owned(), "child-of-middle".to_owned());
        cookies.insert(
            "x.y.example.com".to_owned(),
            "deep-child-of-parent".to_owned(),
        );
        cookies.insert(
            "unknown.example.org".to_owned(),
            "unmatched-cookie".to_owned(),
        );
        assert_eq!(
            repo.sync_cookies_by_domain(&cookies)
                .await
                .expect("sync works"),
            2,
            "only the two matched domains are counted"
        );
        let middle_site = repo
            .get_by_id(middle.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(middle_site.cookie.as_deref(), Some("child-of-middle"));
        let parent_site = repo
            .get_by_id(parent.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(parent_site.cookie.as_deref(), Some("deep-child-of-parent"));
        let exact_site = repo
            .get_by_id(exact.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(exact_site.cookie.as_deref(), Some("child-of-exact"));
        database.close().await;
    }

    #[test]
    fn domain_candidates_walk_parent_labels_and_stop_at_two_labels() {
        assert_eq!(
            domain_candidates("a.b.example.com"),
            vec!["a.b.example.com", "b.example.com", "example.com"]
        );
        assert_eq!(domain_candidates("example.com"), vec!["example.com"]);
        assert_eq!(domain_candidates("localhost"), vec!["localhost"]);
    }

    #[test]
    fn cookie_match_candidates_prefer_exact_and_bridge_www() {
        assert_eq!(
            cookie_match_candidates("example.com"),
            vec!["example.com", "www.example.com"]
        );
        assert_eq!(
            cookie_match_candidates("www.example.org"),
            vec!["www.example.org", "example.org"]
        );
        assert_eq!(
            cookie_match_candidates("a.example.com"),
            vec![
                "a.example.com",
                "www.a.example.com",
                "example.com",
                "www.example.com"
            ]
        );
    }

    #[tokio::test]
    async fn cookie_sync_matches_www_and_bare_domains_with_exact_priority() {
        let (database, _dir) = test_database("site-cookie-www-sync").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let www_site = repo
            .create(&new_site("www-site", "www.example.com"))
            .await
            .expect("www site is created");
        let bare_site = repo
            .create(&new_site("bare-site", "example.org"))
            .await
            .expect("bare site is created");
        let exact_site = repo
            .create(&new_site("exact-site", "exact.example.net"))
            .await
            .expect("exact site is created");
        let www_peer = repo
            .create(&new_site("www-peer", "www.exact.example.net"))
            .await
            .expect("www peer is created");

        let peer_before = repo
            .get_by_id(www_peer.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        let mut cookies = HashMap::new();
        cookies.insert("example.com".to_owned(), "sid=from-bare".to_owned());
        cookies.insert("www.example.org".to_owned(), "sid=from-www".to_owned());
        cookies.insert("exact.example.net".to_owned(), "sid=exact".to_owned());
        let updated = repo
            .sync_cookies_by_domain(&cookies)
            .await
            .expect("cookie sync works");
        assert_eq!(updated, 3);

        let www_saved = repo
            .get_by_id(www_site.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(www_saved.cookie.as_deref(), Some("sid=from-bare"));
        let bare_saved = repo
            .get_by_id(bare_site.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(bare_saved.cookie.as_deref(), Some("sid=from-www"));
        let exact_saved = repo
            .get_by_id(exact_site.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(exact_saved.cookie.as_deref(), Some("sid=exact"));
        let peer_saved = repo
            .get_by_id(www_peer.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(peer_saved.cookie, peer_before.cookie);
        database.close().await;
    }

    #[tokio::test]
    async fn site_credentials_are_encrypted_at_rest_and_round_trip() {
        use std::fs;

        use sqlx::Row as _;

        let (database, dir) = test_database("site-vault-at-rest").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let rss_one = "rss-raw-secret-one";
        let cookie_one = "cookie-raw-secret-one";
        let apikey_one = "apikey-raw-secret-one";
        let token_one = "token-raw-secret-one";
        let mut site = new_site("vaulted", "vaulted.example.com");
        site.rss = Some(rss_one.to_owned());
        site.cookie = Some(cookie_one.to_owned());
        site.apikey = Some(apikey_one.to_owned());
        site.token = Some(token_one.to_owned());
        let note_one = json!({
            "search_path": "https://tracker.test/torrents.php?passkey=note-raw-secret-one"
        });
        site.note = Some(note_one.clone());
        let created = repo.create(&site).await.expect("site is created");
        assert_eq!(created.cookie.as_deref(), Some(cookie_one));
        assert_eq!(created.apikey.as_deref(), Some(apikey_one));
        assert_eq!(created.token.as_deref(), Some(token_one));
        assert_eq!(created.rss.as_deref(), Some(rss_one));
        assert_eq!(created.note.as_ref(), Some(&note_one));

        let raw = sqlx::query("SELECT rss, cookie, apikey, token, note FROM site WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("raw row is queryable");
        let raw_rss: Option<String> = raw.try_get("rss").expect("raw rss");
        let raw_cookie: Option<String> = raw.try_get("cookie").expect("raw cookie");
        let raw_apikey: Option<String> = raw.try_get("apikey").expect("raw apikey");
        let raw_token: Option<String> = raw.try_get("token").expect("raw token");
        let raw_note: Option<String> = raw.try_get("note").expect("raw note");
        let raw_note = raw_note.expect("note stored");
        assert!(raw_note.starts_with("enc:v1:"), "note must be ciphertext");
        assert!(
            !raw_note.contains("note-raw-secret-one"),
            "note plaintext must not be stored"
        );
        assert!(raw_note.contains("enc:v1:"));
        for (stored, plaintext) in [
            (&raw_rss, rss_one),
            (&raw_cookie, cookie_one),
            (&raw_apikey, apikey_one),
            (&raw_token, token_one),
        ] {
            let stored = stored.as_deref().expect("credential stored");
            assert!(
                stored.starts_with("enc:v1:"),
                "must be versioned ciphertext: {stored}"
            );
            assert!(!stored.contains(plaintext), "plaintext must not be stored");
            assert_ne!(stored, plaintext);
        }
        assert_ne!(raw_cookie.as_deref(), Some(cookie_one));
        let raw_cookie_one = raw_cookie.expect("cookie stored");

        let cookie_two = "cookie-raw-secret-two";
        let apikey_two = "apikey-raw-secret-two";
        let token_two = "token-raw-secret-two";
        let rss_two = "rss-raw-secret-two";
        let updated = repo
            .update(
                created.id,
                &SitePatch {
                    rss: Some(Some(rss_two.to_owned())),
                    cookie: Some(Some(cookie_two.to_owned())),
                    apikey: Some(Some(apikey_two.to_owned())),
                    token: Some(Some(token_two.to_owned())),
                    note: Some(Some(json!({
                        "search_path": "https://tracker.test/torrents.php?passkey=note-raw-secret-two"
                    }))),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("update works")
            .expect("site exists");
        assert_eq!(updated.cookie.as_deref(), Some(cookie_two));
        assert_eq!(
            updated
                .note
                .as_ref()
                .and_then(|note| note.get("search_path"))
                .and_then(|value| value.as_str()),
            Some("https://tracker.test/torrents.php?passkey=note-raw-secret-two")
        );
        let raw_cookie_two: Option<String> =
            sqlx::query_scalar("SELECT cookie FROM site WHERE id = ?")
                .bind(created.id)
                .fetch_one(database.pool())
                .await
                .expect("raw cookie");
        let raw_cookie_two = raw_cookie_two.expect("cookie stored");
        assert!(raw_cookie_two.starts_with("enc:v1:"));
        assert_ne!(raw_cookie_two, raw_cookie_one);
        assert!(!raw_cookie_two.contains(cookie_two));
        let raw_note_two: Option<String> = sqlx::query_scalar("SELECT note FROM site WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("raw note");
        let raw_note_two = raw_note_two.expect("note stored");
        assert!(raw_note_two.starts_with("enc:v1:"));
        assert_ne!(raw_note_two, raw_note);
        assert!(!raw_note_two.contains("note-raw-secret-two"));

        // 同一明文两次写入必须因随机 Nonce 产生不同密文。
        repo.set_cookie(created.id, "cookie-same-plaintext", None)
            .await
            .expect("set_cookie works");
        let raw_cookie_first: String = sqlx::query_scalar("SELECT cookie FROM site WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        repo.set_cookie(created.id, "cookie-same-plaintext", None)
            .await
            .expect("set_cookie works");
        let raw_cookie_second: String = sqlx::query_scalar("SELECT cookie FROM site WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        assert_ne!(raw_cookie_first, raw_cookie_second);
        let after_set = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(after_set.cookie.as_deref(), Some("cookie-same-plaintext"));

        // CookieCloud 同步路径同样按 row_id 加密，读取透明解密。
        let mut cookies = HashMap::new();
        cookies.insert(
            "vaulted.example.com".to_owned(),
            "cookie-sync-plaintext".to_owned(),
        );
        assert_eq!(
            repo.sync_cookies_by_domain(&cookies)
                .await
                .expect("sync works"),
            1
        );
        let raw_sync_cookie: String = sqlx::query_scalar("SELECT cookie FROM site WHERE id = ?")
            .bind(created.id)
            .fetch_one(database.pool())
            .await
            .expect("raw cookie");
        assert!(raw_sync_cookie.starts_with("enc:v1:"));
        assert!(!raw_sync_cookie.contains("cookie-sync-plaintext"));
        assert_ne!(raw_sync_cookie, "cookie-sync-plaintext");
        let after_sync = repo
            .get_by_id(created.id)
            .await
            .expect("lookup works")
            .expect("site exists");
        assert_eq!(after_sync.cookie.as_deref(), Some("cookie-sync-plaintext"));

        // 显式清空 -> SQL NULL，而不是空串/明文。
        let cleared = repo
            .update(
                created.id,
                &SitePatch {
                    cookie: Some(None),
                    apikey: Some(None),
                    token: Some(None),
                    rss: Some(None),
                    note: Some(None),
                    ..SitePatch::default()
                },
            )
            .await
            .expect("clear works")
            .expect("site exists");
        assert_eq!(cleared.cookie, None);
        let raw_cleared: Option<String> =
            sqlx::query_scalar("SELECT cookie FROM site WHERE id = ?")
                .bind(created.id)
                .fetch_one(database.pool())
                .await
                .expect("raw cookie");
        assert_eq!(raw_cleared, None);
        let raw_note_cleared: Option<String> =
            sqlx::query_scalar("SELECT note FROM site WHERE id = ?")
                .bind(created.id)
                .fetch_one(database.pool())
                .await
                .expect("raw note");
        assert_eq!(raw_note_cleared, None);
        assert_eq!(cleared.note, None);

        // 关闭连接池后扫描 SQLite 主文件及 WAL/SHM，确认任何明文子串都未落盘。
        let db_path = dir.path().join("omnipilot.db");
        drop(repo);
        database.close().await;
        let mut bytes = fs::read(&db_path).expect("db file is readable");
        for suffix in ["-wal", "-shm"] {
            let sidecar = dir.path().join(format!("omnipilot.db{suffix}"));
            if let Ok(sidecar_bytes) = fs::read(&sidecar) {
                bytes.extend_from_slice(&sidecar_bytes);
            }
        }
        let haystack = String::from_utf8_lossy(&bytes);
        for plaintext in [
            rss_one,
            cookie_one,
            apikey_one,
            token_one,
            rss_two,
            cookie_two,
            apikey_two,
            token_two,
            "cookie-same-plaintext",
            "cookie-sync-plaintext",
            "note-raw-secret-one",
            "note-raw-secret-two",
        ] {
            assert!(
                !haystack.contains(plaintext),
                "plaintext credential leaked to SQLite files: {plaintext}"
            );
        }
    }

    #[tokio::test]
    async fn site_repo_rejects_url_query_or_fragment_and_limits_active_sites() {
        let (database, _dir) = test_database("site-url-query-and-limit").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        for url in [
            "https://tracker.example/?token=secret",
            "https://tracker.example/#fragment",
        ] {
            let mut site = new_site("bad", "bad.example.com");
            site.url = url.to_owned();
            let error = repo
                .create(&site)
                .await
                .expect_err("url query/fragment must be rejected");
            assert!(
                matches!(error, StorageError::InvalidData(ref message) if message.contains("must not contain query or fragment")),
                "unexpected error: {error:?}"
            );
        }
        assert!(repo.list_all().await.expect("list works").is_empty());

        let created = repo
            .create(&new_site("good", "good.example.com"))
            .await
            .expect("site is created");
        for url in [
            "https://tracker.example/?passkey=secret",
            "https://tracker.example/#fragment",
        ] {
            let error = repo
                .update(
                    created.id,
                    &SitePatch {
                        url: Some(url.to_owned()),
                        ..SitePatch::default()
                    },
                )
                .await
                .expect_err("url query/fragment must be rejected on update");
            assert!(
                matches!(error, StorageError::InvalidData(ref message) if message.contains("must not contain query or fragment")),
                "unexpected error: {error:?}"
            );
            let unchanged = repo
                .get_by_id(created.id)
                .await
                .expect("lookup works")
                .expect("site exists");
            assert_eq!(unchanged.url, created.url);
        }

        for index in 0..70 {
            let mut site = new_site(
                &format!("limited-{index}"),
                &format!("limited-{index}.example.com"),
            );
            site.pri = i64::from(index);
            repo.create(&site).await.expect("site is created");
        }
        assert!(
            repo.list_active_limited(0)
                .await
                .expect("zero limit works")
                .is_empty()
        );
        let limited = repo
            .list_active_limited(64)
            .await
            .expect("limited list works");
        assert_eq!(limited.len(), 64);
        let names: Vec<&str> = limited.iter().map(|site| site.name.as_str()).collect();
        assert_eq!(names.first().copied(), Some("limited-0"));
        assert_eq!(names.last().copied(), Some("limited-62"));
        let all = repo.list_active().await.expect("active list works");
        assert_eq!(all.len(), 71);
        assert_eq!(
            limited.iter().map(|site| site.id).collect::<Vec<_>>(),
            all.iter().take(64).map(|site| site.id).collect::<Vec<_>>()
        );
        database.close().await;
    }

    #[tokio::test]
    async fn site_credentials_fail_closed_on_tamper_wrong_key_and_cross_row_swap() {
        use sqlx::Row as _;

        fn tamper_base64_char(ciphertext: &str) -> String {
            let mut bytes = ciphertext.as_bytes().to_vec();
            let last = bytes.len().saturating_sub(1);
            bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
            String::from_utf8(bytes).expect("base64 is ASCII")
        }

        let (database, _dir) = test_database("site-vault-tamper").await;
        let repo = SiteRepo::new(database.pool().clone(), test_vault());
        let mut first_site = new_site("first-vault", "first-vault.example.com");
        first_site.rss = Some("rss-first-plaintext".to_owned());
        first_site.cookie = Some("cookie-first-plaintext".to_owned());
        first_site.apikey = Some("apikey-first-plaintext".to_owned());
        first_site.token = Some("token-first-plaintext".to_owned());
        let first = repo.create(&first_site).await.expect("first created");
        let mut second_site = new_site("second-vault", "second-vault.example.com");
        second_site.rss = Some("rss-second-plaintext".to_owned());
        second_site.cookie = Some("cookie-second-plaintext".to_owned());
        second_site.apikey = Some("apikey-second-plaintext".to_owned());
        second_site.token = Some("token-second-plaintext".to_owned());
        let second = repo.create(&second_site).await.expect("second created");

        let raw_row = sqlx::query("SELECT rss, cookie, apikey, token FROM site WHERE id = ?")
            .bind(first.id)
            .fetch_one(database.pool())
            .await
            .expect("raw row");
        let first_values = [
            (
                "rss",
                raw_row
                    .try_get::<Option<String>, _>("rss")
                    .expect("raw rss")
                    .expect("rss stored"),
            ),
            (
                "cookie",
                raw_row
                    .try_get::<Option<String>, _>("cookie")
                    .expect("raw cookie")
                    .expect("cookie stored"),
            ),
            (
                "apikey",
                raw_row
                    .try_get::<Option<String>, _>("apikey")
                    .expect("raw apikey")
                    .expect("apikey stored"),
            ),
            (
                "token",
                raw_row
                    .try_get::<Option<String>, _>("token")
                    .expect("raw token")
                    .expect("token stored"),
            ),
        ];
        let first_cookie = first_values[1].1.clone();
        let second_cookie: String = sqlx::query_scalar("SELECT cookie FROM site WHERE id = ?")
            .bind(second.id)
            .fetch_one(database.pool())
            .await
            .expect("raw second cookie");
        assert!(second_cookie.starts_with("enc:v1:"));

        // 跨行挪用：row 1 的密文复制到 row 2 同一列必须失败。
        sqlx::query("UPDATE site SET cookie = ? WHERE id = ?")
            .bind(&first_cookie)
            .bind(second.id)
            .execute(database.pool())
            .await
            .expect("swap cookie");
        assert!(matches!(
            repo.get_by_id(second.id).await,
            Err(StorageError::Encryption(_))
        ));
        sqlx::query("UPDATE site SET cookie = ? WHERE id = ?")
            .bind(&second_cookie)
            .bind(second.id)
            .execute(database.pool())
            .await
            .expect("restore second cookie");
        assert!(repo.get_by_id(second.id).await.expect("readable").is_some());

        // 跨列挪用：cookie 密文放到同一行的 apikey 列必须失败。
        let first_apikey = first_values[2].1.clone();
        sqlx::query("UPDATE site SET apikey = ? WHERE id = ?")
            .bind(&first_cookie)
            .bind(first.id)
            .execute(database.pool())
            .await
            .expect("swap column");
        assert!(matches!(
            repo.get_by_id(first.id).await,
            Err(StorageError::Encryption(_))
        ));
        sqlx::query("UPDATE site SET apikey = ? WHERE id = ?")
            .bind(&first_apikey)
            .bind(first.id)
            .execute(database.pool())
            .await
            .expect("restore apikey");
        assert!(repo.get_by_id(first.id).await.expect("readable").is_some());

        // 逐列篡改密文任一字节都必须 fail-closed。
        for (column, original) in &first_values {
            let tampered = tamper_base64_char(original);
            let sql = format!("UPDATE site SET {column} = ? WHERE id = ?");
            sqlx::query(&sql)
                .bind(&tampered)
                .bind(first.id)
                .execute(database.pool())
                .await
                .expect("tamper write");
            assert!(
                matches!(
                    repo.get_by_id(first.id).await,
                    Err(StorageError::Encryption(_))
                ),
                "{column} tamper must fail"
            );
            let restore_sql = format!("UPDATE site SET {column} = ? WHERE id = ?");
            sqlx::query(&restore_sql)
                .bind(original)
                .bind(first.id)
                .execute(database.pool())
                .await
                .expect("restore tamper");
            assert!(repo.get_by_id(first.id).await.expect("readable").is_some());
        }

        // 错密钥：所有读取路径都必须报错，不能回退为明文。
        let wrong_vault =
            CredentialVault::from_master_key(&[0x11; 32]).expect("wrong vault builds");
        let wrong_repo = SiteRepo::new(database.pool().clone(), wrong_vault);
        assert!(matches!(
            wrong_repo.get_by_id(first.id).await,
            Err(StorageError::Encryption(_))
        ));
        assert!(matches!(
            wrong_repo.list_all().await,
            Err(StorageError::Encryption(_))
        ));
        assert!(matches!(
            wrong_repo.list_active().await,
            Err(StorageError::Encryption(_))
        ));
        assert!(matches!(
            wrong_repo.get_by_domain("first-vault.example.com").await,
            Err(StorageError::Encryption(_))
        ));

        // 缺少版本前缀的明文注入必须报错，绝不静默当明文返回。
        sqlx::query("UPDATE site SET cookie = ? WHERE id = ?")
            .bind("plaintext-injected-cookie")
            .bind(first.id)
            .execute(database.pool())
            .await
            .expect("inject plaintext");
        assert!(matches!(
            repo.get_by_id(first.id).await,
            Err(StorageError::Encryption(_))
        ));
        sqlx::query("UPDATE site SET cookie = ? WHERE id = ?")
            .bind(&first_cookie)
            .bind(first.id)
            .execute(database.pool())
            .await
            .expect("restore cookie");
        assert!(repo.get_by_id(first.id).await.expect("readable").is_some());
    }
}
