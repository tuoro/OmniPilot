use std::collections::HashMap;
use std::fmt;

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use serde_json::Value;
use sqlx::Row as _;
use sqlx::sqlite::{SqlitePool, SqliteRow};

use crate::clock::utc_now_text;
use crate::error::StorageError;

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
            .field("url", &self.url)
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
            .field("note", &self.note)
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
            .field("url", &self.url)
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
            .field("note", &self.note)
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
            .field("url", &self.url)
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
            .field("note", &self.note)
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
        state.serialize_field("url", &self.url)?;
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
        state.serialize_field("note", &self.note)?;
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

/// 站点仓储，对应 `site` 表。
#[derive(Debug, Clone)]
pub struct SiteRepo {
    pool: SqlitePool,
}

impl SiteRepo {
    /// 使用现有连接池构造仓储。
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// 返回全部站点，按 `pri, id` 升序。
    pub async fn list_all(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM site ORDER BY pri, id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(site_from_row).collect()
    }

    /// 返回全部启用站点，按 `pri, id` 升序。
    pub async fn list_active(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE is_active = 1 ORDER BY pri, id");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(site_from_row).collect()
    }

    /// 返回全部 RSS 地址非空白的站点（不论是否启用），按 `pri, id` 升序。
    pub async fn list_rss(&self) -> Result<Vec<SiteRecord>, StorageError> {
        let sql = format!(
            "SELECT {SITE_COLUMNS} FROM site \
             WHERE rss IS NOT NULL AND TRIM(rss) <> '' ORDER BY pri, id"
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(site_from_row).collect()
    }

    /// 按主键查询站点。
    pub async fn get_by_id(&self, id: i64) -> Result<Option<SiteRecord>, StorageError> {
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(site_from_row).transpose()
    }

    /// 按域名查询站点；入参会先归一化为小写域名键。
    pub async fn get_by_domain(&self, domain: &str) -> Result<Option<SiteRecord>, StorageError> {
        let normalized = normalize_domain(domain);
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE domain = ?");
        let row = sqlx::query(&sql)
            .bind(&normalized)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(site_from_row).transpose()
    }

    /// 创建站点：域名归一化、附加 JSON 序列化并写入当前 UTC 时间。
    pub async fn create(&self, site: &NewSite) -> Result<SiteRecord, StorageError> {
        let domain = normalize_domain(&site.domain);
        let note = encode_optional_json(site.note.as_ref(), "note")?;
        let lst_mod_date = utc_now_text();
        let mut transaction = self.pool.begin().await?;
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
        .bind(&site.rss)
        .bind(&site.cookie)
        .bind(&site.ua)
        .bind(&site.apikey)
        .bind(&site.token)
        .bind(site.proxy)
        .bind(&site.filter)
        .bind(site.render)
        .bind(site.public)
        .bind(&note)
        .bind(site.limit_interval)
        .bind(site.limit_count)
        .bind(site.limit_seconds)
        .bind(site.timeout)
        .bind(site.is_active)
        .bind(&lst_mod_date)
        .bind(&site.downloader)
        .execute(&mut *transaction)
        .await?;
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(result.last_insert_rowid())
            .fetch_one(&mut *transaction)
            .await?;
        let created = site_from_row(&row)?;
        transaction.commit().await?;
        Ok(created)
    }

    /// 原子地部分更新站点；站点不存在返回 `Ok(None)`。
    ///
    /// 所有字段在单条 `UPDATE` 内按当前数据库值计算：省略字段保持原值，
    /// `Some(None)` 清空，`Some(Some(value))` 写入；不会覆盖并发修改的其他字段。
    pub async fn update(
        &self,
        id: i64,
        patch: &SitePatch,
    ) -> Result<Option<SiteRecord>, StorageError> {
        let domain = patch.domain.as_deref().map(normalize_domain);
        let note: Option<Option<String>> = match &patch.note {
            None => None,
            Some(None) => Some(None),
            Some(Some(value)) => Some(Some(serde_json::to_string(value).map_err(|error| {
                StorageError::InvalidData(format!("invalid note JSON: {error}"))
            })?)),
        };
        let rss_value = patch.rss.as_ref().and_then(|value| value.as_deref());
        let cookie_value = patch.cookie.as_ref().and_then(|value| value.as_deref());
        let ua_value = patch.ua.as_ref().and_then(|value| value.as_deref());
        let apikey_value = patch.apikey.as_ref().and_then(|value| value.as_deref());
        let token_value = patch.token.as_ref().and_then(|value| value.as_deref());
        let filter_value = patch.filter.as_ref().and_then(|value| value.as_deref());
        let note_value = note.as_ref().and_then(|value| value.as_deref());
        let limit_interval_value = patch.limit_interval.flatten();
        let limit_count_value = patch.limit_count.flatten();
        let limit_seconds_value = patch.limit_seconds.flatten();
        let downloader_value = patch.downloader.as_ref().and_then(|value| value.as_deref());

        let mut transaction = self.pool.begin().await?;
        let result = sqlx::query(UPDATE_SITE)
            .bind(patch.name.as_deref())
            .bind(domain.as_deref())
            .bind(patch.url.as_deref())
            .bind(patch.pri)
            .bind(patch.rss.is_some())
            .bind(rss_value)
            .bind(patch.cookie.is_some())
            .bind(cookie_value)
            .bind(patch.ua.is_some())
            .bind(ua_value)
            .bind(patch.apikey.is_some())
            .bind(apikey_value)
            .bind(patch.token.is_some())
            .bind(token_value)
            .bind(patch.proxy)
            .bind(patch.filter.is_some())
            .bind(filter_value)
            .bind(patch.render)
            .bind(patch.public)
            .bind(patch.note.is_some())
            .bind(note_value)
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
            .await?;
        if result.rows_affected() == 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let sql = format!("SELECT {SITE_COLUMNS} FROM site WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await?;
        let updated = row.as_ref().map(site_from_row).transpose()?;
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
        let result = sqlx::query("UPDATE site SET cookie = ?, ua = COALESCE(?, ua) WHERE id = ?")
            .bind(cookie)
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
    /// 每个映射键先经 [`normalize_domain`] 归一化再匹配 `site.domain`；
    /// 未匹配的域名与空域名不计入返回值。
    pub async fn sync_cookies_by_domain(
        &self,
        cookies: &HashMap<String, String>,
    ) -> Result<u64, StorageError> {
        let mut transaction = self.pool.begin().await?;
        let mut updated = 0_u64;
        for (domain, cookie) in cookies {
            let normalized = normalize_domain(domain);
            if normalized.is_empty() {
                continue;
            }
            let result = sqlx::query("UPDATE site SET cookie = ? WHERE domain = ?")
                .bind(cookie)
                .bind(&normalized)
                .execute(&mut *transaction)
                .await?;
            updated = updated.saturating_add(result.rows_affected());
        }
        transaction.commit().await?;
        Ok(updated)
    }
}

fn site_from_row(row: &SqliteRow) -> Result<SiteRecord, StorageError> {
    let note_raw: Option<String> = row.try_get("note")?;
    Ok(SiteRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        domain: row.try_get("domain")?,
        url: row.try_get("url")?,
        pri: row.try_get("pri")?,
        rss: row.try_get("rss")?,
        cookie: row.try_get("cookie")?,
        ua: row.try_get("ua")?,
        apikey: row.try_get("apikey")?,
        token: row.try_get("token")?,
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::{NewSite, SitePatch, SiteRepo, normalize_domain};
    use crate::database::Database;
    use crate::test_support::{temp_dir, test_database};

    const RSS_URL: &str = "https://rss-secret.example.com/feed.xml";
    const COOKIE_VALUE: &str = "session=site-cookie-secret";
    const APIKEY_VALUE: &str = "site-apikey-secret";
    const TOKEN_VALUE: &str = "site-token-secret";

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
        let repo = SiteRepo::new(database.pool().clone());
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
        let repo = SiteRepo::new(database.pool().clone());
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
        let repo = SiteRepo::new(database.pool().clone());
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
        let repo = SiteRepo::new(database.pool().clone());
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
        let repo = SiteRepo::new(database.pool().clone());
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
        let repo = SiteRepo::new(database.pool().clone());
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
        let repo = SiteRepo::new(database.pool().clone());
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
}
