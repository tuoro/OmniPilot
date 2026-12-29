//! 站点管理 API：站点 CRUD、优先级、Cookie、CookieCloud、统计、连通性测试与资源浏览。

use std::net::IpAddr;

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use mp_clients::{CookieCloudClient, CookieCloudConfig, validate_site_url};
use mp_core::ApiResponse;
use mp_engine::TorrentInfo;
use mp_storage::{NewSite, SitePatch, SiteRecord, normalize_domain};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::api::search::map_search_error;
use crate::api::validation::{
    body_rejection, field_error, paginate, paginated_response, parse_page, parse_query_text,
    path_rejection, query_rejection,
};
use crate::auth::{AuthUser, Superuser, current_timestamp};
use crate::error::ApiError;
use crate::state::{AppState, get_config_cached};

const DEFAULT_SITE_PAGE_SIZE: u32 = 50;
const MAX_SITE_PAGE_SIZE: u32 = 200;

const MAX_SITE_NAME_CHARS: usize = 128;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_SITE_URL_BYTES: usize = 2048;
const MAX_RSS_BYTES: usize = 4096;
const MAX_UA_BYTES: usize = 1024;
const MAX_COOKIE_BYTES: usize = 16 * 1024;
const MAX_CREDENTIAL_BYTES: usize = 4096;
const MAX_FILTER_BYTES: usize = 4096;
const MAX_DOWNLOADER_BYTES: usize = 128;
const MAX_NOTE_BYTES: usize = 16 * 1024;
const MAX_KEYWORD_BYTES: usize = 512;
const MAX_MTYPE_BYTES: usize = 64;
const MAX_CAT_BYTES: usize = 512;
const MAX_PRIORITY_UPDATES: usize = 1000;

const DEFAULT_SITE_PRI: i64 = 0;
const DEFAULT_SITE_TIMEOUT: i64 = 15;
const MIN_SITE_TIMEOUT: i64 = 3;
const MAX_SITE_TIMEOUT: i64 = 60;
const MAX_SITE_PRI: i64 = 10_000;
const MAX_LIMIT_INTERVAL: i64 = 3600;
const MAX_LIMIT_COUNT: i64 = 1000;
const MAX_LIMIT_SECONDS: i64 = 3600;

/// 普通用户可见的站点最小投影。
#[derive(Debug, Serialize)]
struct SiteOption {
    id: i64,
    name: String,
    is_active: bool,
}

impl From<&SiteRecord> for SiteOption {
    fn from(site: &SiteRecord) -> Self {
        Self {
            id: site.id,
            name: site.name.clone(),
            is_active: site.is_active,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct SiteListQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    count: Option<i64>,
}

/// 解析并校验路径中的站点主键；非法值返回 422。
fn parse_site_id_path(path: Result<Path<String>, PathRejection>) -> Result<i64, ApiError> {
    let Path(raw) = path.map_err(|_| path_rejection())?;
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| field_error("path", "site_id", "site_id 必须为正整数"))
}

/// `GET /api/v1/site/` 与 `GET /api/v1/site/rss` 共用：超管看脱敏全量记录，
/// 普通用户只看启用站点的最小选项。
async fn site_collection(
    state: &AppState,
    auth: &AuthUser,
    query: SiteListQuery,
    rss_only: bool,
) -> Result<Response, ApiError> {
    let records = if rss_only {
        state.sites.list_rss().await.map_err(ApiError::internal)?
    } else if auth.user.is_superuser {
        state.sites.list_all().await.map_err(ApiError::internal)?
    } else {
        state
            .sites
            .list_active()
            .await
            .map_err(ApiError::internal)?
    };
    let projected: Vec<Value> = if auth.user.is_superuser {
        records
            .iter()
            .map(|site| serde_json::to_value(site).map_err(ApiError::internal))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        records
            .iter()
            .filter(|site| site.is_active)
            .map(|site| serde_json::to_value(SiteOption::from(site)).map_err(ApiError::internal))
            .collect::<Result<Vec<_>, _>>()?
    };
    paginated_response(paginate(
        projected,
        query.page,
        query.count,
        DEFAULT_SITE_PAGE_SIZE,
        MAX_SITE_PAGE_SIZE,
    )?)
}

/// `GET /api/v1/site/`
pub(crate) async fn list_sites(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<SiteListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    site_collection(&state, &auth, query, false).await
}

/// `GET /api/v1/site/rss`
pub(crate) async fn list_rss_sites(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<SiteListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    site_collection(&state, &auth, query, true).await
}

/// `GET /api/v1/site/statistic`
pub(crate) async fn list_statistics(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<SiteListQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let records = state
        .site_stats
        .list_all()
        .await
        .map_err(ApiError::internal)?;
    paginated_response(paginate(
        records,
        query.page,
        query.count,
        DEFAULT_SITE_PAGE_SIZE,
        MAX_SITE_PAGE_SIZE,
    )?)
}

/// `GET /api/v1/site/statistic/{*site_url}`
pub(crate) async fn get_statistic(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<mp_storage::SiteStatisticRecord>>, ApiError> {
    let Path(site_url) = path.map_err(|_| path_rejection())?;
    let domain = normalize_domain(&site_url);
    if domain.is_empty() {
        return Err(ApiError::not_found("站点统计不存在"));
    }
    let record = state
        .site_stats
        .get_by_domain(&domain)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("站点统计不存在"))?;
    Ok(Json(ApiResponse::ok(record)))
}

/// `GET /api/v1/site/domain/{site_url}`：按归一化域名查询，凭据由存储层脱敏。
pub(crate) async fn get_site_by_domain(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<SiteRecord>>, ApiError> {
    let Path(site_url) = path.map_err(|_| path_rejection())?;
    let domain = normalize_domain(&site_url);
    if domain.is_empty() {
        return Err(ApiError::not_found("站点不存在"));
    }
    let site = state
        .sites
        .get_by_domain(&domain)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("站点不存在"))?;
    Ok(Json(ApiResponse::ok(site)))
}

/// `GET /api/v1/site/{site_id}`
pub(crate) async fn get_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<SiteRecord>>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let site = state
        .sites
        .get_by_id(site_id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("站点不存在"))?;
    Ok(Json(ApiResponse::ok(site)))
}

/// 站点名称：去除首尾空白后 1..=128 字符，不含控制字符。
fn validate_name(value: Option<&str>) -> Result<String, ApiError> {
    let trimmed = value.unwrap_or_default().trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_SITE_NAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("站点名称长度须为1至{MAX_SITE_NAME_CHARS}位"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "name", "站点名称不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn is_valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > MAX_DOMAIN_BYTES {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// 域名：归一化（去 scheme/path/port/尾点、小写）后必须是合法主机名或 IP。
fn validate_domain_field(value: Option<&str>) -> Result<String, ApiError> {
    let domain = normalize_domain(value.unwrap_or_default());
    if domain.is_empty() || !is_valid_host(&domain) {
        return Err(field_error("body", "domain", "站点域名不合法"));
    }
    Ok(domain)
}

/// 站点地址：必须是绝对 http/https URL，且不含 userinfo/query/fragment。
fn validate_url_field(value: Option<&str>) -> Result<String, ApiError> {
    let raw = value.unwrap_or_default().trim();
    if raw.is_empty() {
        return Err(field_error("body", "url", "站点地址不能为空"));
    }
    if raw.len() > MAX_SITE_URL_BYTES {
        return Err(field_error("body", "url", "站点地址过长"));
    }
    let parsed = validate_site_url(raw).map_err(|_| {
        field_error(
            "body",
            "url",
            "站点地址不合法，仅支持 http/https 且不得包含用户信息",
        )
    })?;
    Ok(parsed.to_string())
}

fn validate_pri(value: i64) -> Result<i64, ApiError> {
    if !(0..=MAX_SITE_PRI).contains(&value) {
        return Err(field_error(
            "body",
            "pri",
            format!("pri 必须在 0 至 {MAX_SITE_PRI} 之间"),
        ));
    }
    Ok(value)
}

fn validate_timeout(value: i64) -> Result<i64, ApiError> {
    if !(MIN_SITE_TIMEOUT..=MAX_SITE_TIMEOUT).contains(&value) {
        return Err(field_error(
            "body",
            "timeout",
            format!("timeout 必须在 {MIN_SITE_TIMEOUT} 至 {MAX_SITE_TIMEOUT} 之间"),
        ));
    }
    Ok(value)
}

fn validate_limit_interval(value: i64) -> Result<i64, ApiError> {
    if !(1..=MAX_LIMIT_INTERVAL).contains(&value) {
        return Err(field_error(
            "body",
            "limit_interval",
            format!("limit_interval 必须在 1 至 {MAX_LIMIT_INTERVAL} 之间"),
        ));
    }
    Ok(value)
}

fn validate_limit_count(value: i64) -> Result<i64, ApiError> {
    if !(1..=MAX_LIMIT_COUNT).contains(&value) {
        return Err(field_error(
            "body",
            "limit_count",
            format!("limit_count 必须在 1 至 {MAX_LIMIT_COUNT} 之间"),
        ));
    }
    Ok(value)
}

fn validate_limit_seconds(value: i64) -> Result<i64, ApiError> {
    if !(0..=MAX_LIMIT_SECONDS).contains(&value) {
        return Err(field_error(
            "body",
            "limit_seconds",
            format!("limit_seconds 必须在 0 至 {MAX_LIMIT_SECONDS} 之间"),
        ));
    }
    Ok(value)
}

/// 可选文本字段：去首尾空白，空串归一化为 `None`，限制字节数并按需拒绝控制字符。
fn validate_optional_text(
    value: Option<&str>,
    field: &str,
    max_bytes: usize,
    reject_control: bool,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes {
        return Err(field_error(
            "body",
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    if reject_control && trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能包含控制字符"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// 凭据字段（rss/cookie/apikey/token）：空值归一化为 `None`，拒绝控制字符。
fn validate_secret(
    value: Option<&str>,
    field: &str,
    max_bytes: usize,
) -> Result<Option<String>, ApiError> {
    validate_optional_text(value, field, max_bytes, true)
}

/// 凭据更新语义：缺失或 `[REDACTED]` 占位保留原值；显式 `null`/空串仅在
/// `can_clear`（超管）时清空，否则保留；非空值校验后写入。
fn secret_patch(
    value: Option<Option<&str>>,
    field: &str,
    max_bytes: usize,
    can_clear: bool,
) -> Result<Option<Option<String>>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(raw) = value else {
        return Ok(if can_clear { Some(None) } else { None });
    };
    let trimmed = raw.trim();
    if trimmed == "[REDACTED]" {
        return Ok(None);
    }
    if trimmed.is_empty() {
        return Ok(if can_clear { Some(None) } else { None });
    }
    if trimmed.len() > max_bytes {
        return Err(field_error(
            "body",
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            field,
            format!("{field} 不能包含控制字符"),
        ));
    }
    Ok(Some(Some(trimmed.to_owned())))
}

/// `note` 必须是 JSON 对象且序列化后不超过 16 KiB；`null` 归一化为 `None`。
fn validate_note(value: Option<Value>) -> Result<Option<Value>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if !value.is_object() {
        return Err(field_error("body", "note", "note 必须为 JSON 对象"));
    }
    let serialized = serde_json::to_vec(&value).map_err(ApiError::internal)?;
    if serialized.len() > MAX_NOTE_BYTES {
        return Err(field_error("body", "note", "note 大小不能超过 16 KiB"));
    }
    Ok(Some(value))
}

/// 可清空文本字段的补丁语义：缺失=保留，`null`/空串=清空，非空=校验后设置。
fn optional_text_patch(
    value: Option<Option<String>>,
    field: &str,
    max_bytes: usize,
    reject_control: bool,
) -> Result<Option<Option<String>>, ApiError> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(text)) => Ok(Some(validate_optional_text(
            Some(&text),
            field,
            max_bytes,
            reject_control,
        )?)),
    }
}

fn note_patch(value: Option<Option<Value>>) -> Result<Option<Option<Value>>, ApiError> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(value)) => Ok(Some(validate_note(Some(value))?)),
    }
}

fn limit_patch(
    value: Option<Option<i64>>,
    validator: fn(i64) -> Result<i64, ApiError>,
) -> Result<Option<Option<i64>>, ApiError> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(value)) => Ok(Some(Some(validator(value)?))),
    }
}

/// 兼容布尔或 0/1 数值的布尔字段反序列化。
fn deserialize_boolish<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(flag)),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(0) => Ok(Some(false)),
            Some(1) => Ok(Some(true)),
            _ => Err(serde::de::Error::custom("布尔字段仅支持 true/false 或 0/1")),
        },
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Some(true)),
            "false" | "0" => Ok(Some(false)),
            _ => Err(serde::de::Error::custom("布尔字段仅支持 true/false 或 0/1")),
        },
        Some(_) => Err(serde::de::Error::custom("布尔字段仅支持 true/false 或 0/1")),
    }
}

/// 区分“字段缺失（保留原值）”与“显式 null（清空）”的双层 Option 反序列化。
fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub(crate) struct SiteCreateRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    pri: Option<i64>,
    #[serde(default)]
    rss: Option<String>,
    #[serde(default)]
    cookie: Option<String>,
    #[serde(default)]
    ua: Option<String>,
    #[serde(default)]
    apikey: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    proxy: Option<bool>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    render: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    public: Option<bool>,
    #[serde(default)]
    note: Option<Value>,
    #[serde(default)]
    limit_interval: Option<i64>,
    #[serde(default)]
    limit_count: Option<i64>,
    #[serde(default)]
    limit_seconds: Option<i64>,
    #[serde(default)]
    timeout: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    is_active: Option<bool>,
    #[serde(default)]
    downloader: Option<String>,
}

/// `POST /api/v1/site/`：新增站点。
pub(crate) async fn create_site(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<SiteCreateRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(request.name.as_deref())?;
    let domain = validate_domain_field(request.domain.as_deref())?;
    let url = validate_url_field(request.url.as_deref())?;
    let pri = match request.pri {
        Some(value) => validate_pri(value)?,
        None => DEFAULT_SITE_PRI,
    };
    let timeout = match request.timeout {
        Some(value) => validate_timeout(value)?,
        None => DEFAULT_SITE_TIMEOUT,
    };
    let limit_interval = match request.limit_interval {
        Some(value) => Some(validate_limit_interval(value)?),
        None => None,
    };
    let limit_count = match request.limit_count {
        Some(value) => Some(validate_limit_count(value)?),
        None => None,
    };
    let limit_seconds = match request.limit_seconds {
        Some(value) => Some(validate_limit_seconds(value)?),
        None => None,
    };
    let new_site = NewSite {
        name,
        domain,
        url,
        pri,
        rss: validate_secret(request.rss.as_deref(), "rss", MAX_RSS_BYTES)?,
        cookie: validate_secret(request.cookie.as_deref(), "cookie", MAX_COOKIE_BYTES)?,
        ua: validate_optional_text(request.ua.as_deref(), "ua", MAX_UA_BYTES, true)?,
        apikey: validate_secret(request.apikey.as_deref(), "apikey", MAX_CREDENTIAL_BYTES)?,
        token: validate_secret(request.token.as_deref(), "token", MAX_CREDENTIAL_BYTES)?,
        proxy: request.proxy.unwrap_or(false),
        filter: validate_optional_text(
            request.filter.as_deref(),
            "filter",
            MAX_FILTER_BYTES,
            false,
        )?,
        render: request.render.unwrap_or(false),
        public: request.public.unwrap_or(false),
        note: validate_note(request.note)?,
        limit_interval,
        limit_count,
        limit_seconds,
        timeout,
        is_active: request.is_active.unwrap_or(true),
        downloader: validate_optional_text(
            request.downloader.as_deref(),
            "downloader",
            MAX_DOWNLOADER_BYTES,
            true,
        )?,
    };
    state
        .sites
        .create(&new_site)
        .await
        .map_err(map_site_storage_error)?;
    Ok(Json(ApiResponse::success()))
}

/// 站点写入的存储错误映射：域名唯一冲突 409，其余按内部错误处理。
fn map_site_storage_error(error: mp_storage::StorageError) -> ApiError {
    match error {
        mp_storage::StorageError::SiteDomainConflict(domain) => {
            ApiError::conflict(format!("站点域名已存在: {domain}"))
        }
        other => ApiError::internal(other),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct SiteUpdateRequest {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    pri: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    rss: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    cookie: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    ua: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    apikey: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    token: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    proxy: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    filter: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    render: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    public: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    note: Option<Option<Value>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    limit_interval: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    limit_count: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    limit_seconds: Option<Option<i64>>,
    #[serde(default)]
    timeout: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_boolish")]
    is_active: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    downloader: Option<Option<String>>,
}

/// `PUT /api/v1/site/`：更新站点。缺失或 `[REDACTED]` 凭据保留原值；超管可显式
/// `null`/空串清空凭据；非超管不得修改域名或站点地址。
pub(crate) async fn update_site(
    State(state): State<AppState>,
    auth: AuthUser,
    payload: Result<Json<SiteUpdateRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let id = request
        .id
        .filter(|id| *id > 0)
        .ok_or_else(|| field_error("body", "id", "id 必须为正整数"))?;
    let existing = state
        .sites
        .get_by_id(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("站点不存在"))?;
    let can_clear = auth.user.is_superuser;
    let mut patch = SitePatch::default();
    if let Some(name) = request.name.as_deref() {
        patch.name = Some(validate_name(Some(name))?);
    }
    if let Some(domain) = request.domain.as_deref() {
        let normalized = validate_domain_field(Some(domain))?;
        if !auth.user.is_superuser && normalized != existing.domain {
            return Err(ApiError::forbidden("无权修改站点域名"));
        }
        patch.domain = Some(normalized);
    }
    if let Some(url) = request.url.as_deref() {
        let normalized = validate_url_field(Some(url))?;
        if !auth.user.is_superuser && normalized != existing.url {
            return Err(ApiError::forbidden("无权修改站点地址"));
        }
        patch.url = Some(normalized);
    }
    if let Some(pri) = request.pri {
        patch.pri = Some(validate_pri(pri)?);
    }
    if let Some(timeout) = request.timeout {
        patch.timeout = Some(validate_timeout(timeout)?);
    }
    if let Some(proxy) = request.proxy {
        patch.proxy = Some(proxy);
    }
    if let Some(render) = request.render {
        patch.render = Some(render);
    }
    if let Some(public) = request.public {
        patch.public = Some(public);
    }
    if let Some(is_active) = request.is_active {
        patch.is_active = Some(is_active);
    }
    patch.rss = secret_patch(
        request.rss.as_ref().map(|value| value.as_deref()),
        "rss",
        MAX_RSS_BYTES,
        can_clear,
    )?;
    patch.cookie = secret_patch(
        request.cookie.as_ref().map(|value| value.as_deref()),
        "cookie",
        MAX_COOKIE_BYTES,
        can_clear,
    )?;
    patch.apikey = secret_patch(
        request.apikey.as_ref().map(|value| value.as_deref()),
        "apikey",
        MAX_CREDENTIAL_BYTES,
        can_clear,
    )?;
    patch.token = secret_patch(
        request.token.as_ref().map(|value| value.as_deref()),
        "token",
        MAX_CREDENTIAL_BYTES,
        can_clear,
    )?;
    patch.ua = optional_text_patch(request.ua, "ua", MAX_UA_BYTES, true)?;
    patch.filter = optional_text_patch(request.filter, "filter", MAX_FILTER_BYTES, false)?;
    patch.downloader =
        optional_text_patch(request.downloader, "downloader", MAX_DOWNLOADER_BYTES, true)?;
    patch.note = note_patch(request.note)?;
    patch.limit_interval = limit_patch(request.limit_interval, validate_limit_interval)?;
    patch.limit_count = limit_patch(request.limit_count, validate_limit_count)?;
    patch.limit_seconds = limit_patch(request.limit_seconds, validate_limit_seconds)?;

    let updated = state
        .sites
        .update(id, &patch)
        .await
        .map_err(map_site_storage_error)?;
    if updated.is_none() {
        return Err(ApiError::not_found("站点不存在"));
    }
    // 站点限流/熔断/并发配置可能已变化，驱逐运行期状态让下一次请求重新加载。
    state.http.evict_site(id);
    Ok(Json(ApiResponse::success()))
}

/// `DELETE /api/v1/site/{site_id}`：删除站点并驱逐其运行期流控/熔断状态。
pub(crate) async fn delete_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let deleted = state
        .sites
        .delete(site_id)
        .await
        .map_err(ApiError::internal)?;
    if !deleted {
        return Err(ApiError::not_found("站点不存在"));
    }
    state.http.evict_site(site_id);
    Ok(Json(ApiResponse::success()))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SitePriorityUpdate {
    id: i64,
    pri: i64,
}

/// `POST /api/v1/site/priorities`：事务批量更新站点优先级。
pub(crate) async fn update_priorities(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<Vec<SitePriorityUpdate>>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let Json(updates) = payload.map_err(|_| body_rejection())?;
    if updates.len() > MAX_PRIORITY_UPDATES {
        return Err(field_error(
            "body",
            "priorities",
            format!("单次最多更新 {MAX_PRIORITY_UPDATES} 个站点优先级"),
        ));
    }
    let mut pairs = Vec::with_capacity(updates.len());
    for update in updates {
        if update.id <= 0 {
            return Err(field_error("body", "id", "id 必须为正整数"));
        }
        pairs.push((update.id, validate_pri(update.pri)?));
    }
    state
        .sites
        .update_priorities(&pairs)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(ApiResponse::success()))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SiteCookieSetRequest {
    #[serde(default)]
    cookie: Option<String>,
    #[serde(default)]
    ua: Option<String>,
}

/// `POST /api/v1/site/cookie/{site_id}/set`：直接保存浏览器 Cookie 与 UA。
pub(crate) async fn set_site_cookie(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    payload: Result<Json<SiteCookieSetRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let cookie = request.cookie.as_deref().map(str::trim).unwrap_or_default();
    if cookie.is_empty() {
        return Err(field_error("body", "cookie", "cookie 不能为空"));
    }
    if cookie.len() > MAX_COOKIE_BYTES {
        return Err(field_error(
            "body",
            "cookie",
            format!("cookie 长度不能超过 {MAX_COOKIE_BYTES} 字节"),
        ));
    }
    if cookie.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            "cookie",
            "cookie 不能包含控制字符或换行",
        ));
    }
    let ua = validate_optional_text(request.ua.as_deref(), "ua", MAX_UA_BYTES, true)?;
    let updated = state
        .sites
        .set_cookie(site_id, cookie, ua.as_deref())
        .await
        .map_err(ApiError::internal)?;
    if !updated {
        return Err(ApiError::not_found("站点不存在"));
    }
    Ok(Json(ApiResponse::success()))
}

fn config_string(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => None,
    }
}

fn parse_blacklist(value: Option<Value>) -> Vec<String> {
    let mut entries = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed.len() <= 253 && entries.len() < 64 {
            entries.push(trimmed.to_owned());
        }
    };
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    push(text);
                }
            }
        }
        Some(Value::String(text)) => {
            for token in text.split(',') {
                push(token);
            }
        }
        _ => {}
    }
    entries
}

fn cookiecloud_invalid() -> ApiError {
    ApiError::bad_request("CookieCloud参数不正确")
}

async fn load_cookiecloud_config(state: &AppState) -> Result<CookieCloudConfig, ApiError> {
    let host = get_config_cached(state, "COOKIECLOUD_HOST")
        .await
        .map_err(ApiError::internal)?;
    let key = get_config_cached(state, "COOKIECLOUD_KEY")
        .await
        .map_err(ApiError::internal)?;
    let password = get_config_cached(state, "COOKIECLOUD_PASSWORD")
        .await
        .map_err(ApiError::internal)?;
    let blacklist = get_config_cached(state, "COOKIECLOUD_BLACKLIST")
        .await
        .map_err(ApiError::internal)?;
    let host = config_string(host).ok_or_else(cookiecloud_invalid)?;
    let key = config_string(key).ok_or_else(cookiecloud_invalid)?;
    let password = config_string(password).ok_or_else(cookiecloud_invalid)?;
    Ok(CookieCloudConfig {
        host,
        key,
        password,
        blacklist: parse_blacklist(blacklist),
    })
}

/// `POST /api/v1/site/cookiecloud`（以及兼容的 `GET`）：拉取 CookieCloud 并回写站点 Cookie。
pub(crate) async fn sync_cookiecloud(
    State(state): State<AppState>,
    _admin: Superuser,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let config = load_cookiecloud_config(&state).await?;
    let now = current_timestamp()?;
    let sync = CookieCloudClient::new(state.http.clone())
        .fetch(&config, now)
        .await
        .map_err(|error| match error {
            mp_clients::ClientError::Config(_) => cookiecloud_invalid(),
            _ => ApiError::upstream("CookieCloud 同步失败"),
        })?;
    state
        .sites
        .sync_cookies_by_domain(&sync.cookies)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        ApiResponse::success().with_message("CookieCloud同步任务已启动！"),
    ))
}

/// `GET /api/v1/site/test/{site_id}`：连通性测试结果放在 `success`/`message`。
pub(crate) async fn test_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let result = state
        .search
        .test_site(site_id)
        .await
        .map_err(map_search_error)?;
    Ok(Json(ApiResponse {
        success: result.ok,
        message: result.message,
        data: None,
    }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SiteResourceQuery {
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    mtype: Option<String>,
    #[serde(default)]
    cat: Option<String>,
    #[serde(default)]
    page: Option<i64>,
}

/// `GET /api/v1/site/resource/{site_id}`：浏览单个站点资源（站点页从 0 开始）。
pub(crate) async fn browse_site_resources(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<SiteResourceQuery>, QueryRejection>,
) -> Result<Json<ApiResponse<Vec<TorrentInfo>>>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let page = parse_page(query.page, 0, true)?;
    let keyword = parse_query_text(query.keyword.as_deref(), "keyword", MAX_KEYWORD_BYTES)?;
    let mtype = parse_query_text(query.mtype.as_deref(), "mtype", MAX_MTYPE_BYTES)?;
    let cat = parse_query_text(query.cat.as_deref(), "cat", MAX_CAT_BYTES)?;
    if !auth.user.is_superuser {
        let site = state
            .sites
            .get_by_id(site_id)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::not_found("站点不存在"))?;
        if !site.is_active {
            return Err(ApiError::forbidden("站点未启用"));
        }
    }
    let torrents = state
        .search
        .browse_site_torrents(
            site_id,
            keyword.as_deref(),
            mtype.as_deref(),
            cat.as_deref(),
            page,
        )
        .await
        .map_err(map_search_error)?;
    Ok(Json(ApiResponse::ok(torrents)))
}
