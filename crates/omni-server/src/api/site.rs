//! 站点管理 API：CRUD、优先级、Cookie、CookieCloud、统计、连通性测试与资源浏览。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_clients::{CookieCloudClient, CookieCloudConfig, validate_site_url};
use omni_core::{Event, Page};
use omni_storage::{
    NewSite, SitePatch, SiteRecord, SiteStatisticRecord, StorageError, normalize_domain,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::search::map_search_error;
use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, deserialize_double_option, field_error, paginate,
    parse_media_type_input, parse_pagination, parse_query_text, path_rejection, query_rejection,
};
use crate::auth::{AuthUser, Superuser, current_timestamp};
use crate::error::ApiError;
use crate::state::{AppState, get_setting_cached};

const MAX_SITE_NAME_CHARS: usize = 128;
const MAX_DOMAIN_BYTES: usize = 253;
const MAX_SITE_URL_BYTES: usize = 2048;
const MAX_RSS_BYTES: usize = 4096;
const MAX_UA_BYTES: usize = 1024;
const MAX_COOKIE_BYTES: usize = 16 * 1024;
const MAX_CREDENTIAL_BYTES: usize = 4096;
const MAX_FILTER_BYTES: usize = 4096;
const MAX_NOTE_BYTES: usize = 16 * 1024;
const MAX_KEYWORD_BYTES: usize = 512;
const MAX_CAT_BYTES: usize = 512;
const MAX_PRIORITY_UPDATES: usize = 1000;
const DEFAULT_SITE_PRIORITY: i64 = 1;
const DEFAULT_SITE_TIMEOUT: i64 = 15;
const MIN_SITE_TIMEOUT: i64 = 3;
const MAX_SITE_TIMEOUT: i64 = 60;
const MAX_SITE_PRIORITY: i64 = 10_000;
const MAX_LIMIT_INTERVAL: i64 = 3600;
const MAX_LIMIT_COUNT: i64 = 1000;
const MAX_LIMIT_SECONDS: i64 = 3600;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SiteOption {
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
#[serde(deny_unknown_fields)]
pub(crate) struct SiteCreateRequest {
    name: String,
    domain: String,
    url: String,
    #[serde(default)]
    priority: Option<i64>,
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
    #[serde(default)]
    filter: Option<String>,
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
    #[serde(default)]
    is_active: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SitePatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    priority: Option<i64>,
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
    #[serde(default, deserialize_with = "deserialize_double_option")]
    filter: Option<Option<String>>,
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
    #[serde(default)]
    is_active: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SitePriorityUpdate {
    id: i64,
    priority: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SiteCookieRequest {
    #[serde(default)]
    cookie: Option<String>,
    #[serde(default)]
    ua: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SiteResourcesQuery {
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    cat: Option<String>,
    #[serde(default)]
    page: Option<u32>,
    #[serde(default)]
    page_size: Option<u32>,
}

fn parse_site_id_path(path: Result<Path<String>, PathRejection>) -> Result<i64, ApiError> {
    let Path(raw) = path.map_err(|_| path_rejection())?;
    raw.trim()
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| field_error("path", "id", "站点 ID 必须为正整数"))
}

/// `GET /api/v1/sites`：超管看脱敏全量记录，普通用户只看启用站点最小选项。
pub(crate) async fn list_sites(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    if auth.user.is_superuser {
        let (items, total) = state
            .sites
            .list_page(page, page_size)
            .await
            .map_err(ApiError::internal)?;
        Ok(Json(Page::new(items, total, page, page_size)).into_response())
    } else {
        let active = state
            .sites
            .list_active()
            .await
            .map_err(ApiError::internal)?;
        let options: Vec<SiteOption> = active.iter().map(SiteOption::from).collect();
        Ok(Json(paginate(&options, page, page_size)).into_response())
    }
}

/// `POST /api/v1/sites`
pub(crate) async fn create_site(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<SiteCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let domain = validate_domain(&request.domain)?;
    let url = validate_url(&request.url)?;
    let new_site = NewSite {
        name,
        domain,
        url,
        priority: validate_priority(request.priority.unwrap_or(DEFAULT_SITE_PRIORITY))?,
        rss: validate_optional_text(request.rss.as_deref(), "rss", MAX_RSS_BYTES, true)?,
        cookie: validate_optional_text(
            request.cookie.as_deref(),
            "cookie",
            MAX_COOKIE_BYTES,
            true,
        )?,
        ua: validate_optional_text(request.ua.as_deref(), "ua", MAX_UA_BYTES, true)?,
        apikey: validate_optional_text(
            request.apikey.as_deref(),
            "apikey",
            MAX_CREDENTIAL_BYTES,
            true,
        )?,
        token: validate_optional_text(
            request.token.as_deref(),
            "token",
            MAX_CREDENTIAL_BYTES,
            true,
        )?,
        filter: validate_optional_text(
            request.filter.as_deref(),
            "filter",
            MAX_FILTER_BYTES,
            false,
        )?,
        note: validate_note(request.note)?,
        limit_interval: request
            .limit_interval
            .map(validate_limit_interval)
            .transpose()?,
        limit_count: request.limit_count.map(validate_limit_count).transpose()?,
        limit_seconds: request
            .limit_seconds
            .map(validate_limit_seconds)
            .transpose()?,
        timeout: validate_timeout(request.timeout.unwrap_or(DEFAULT_SITE_TIMEOUT))?,
        is_active: request.is_active.unwrap_or(true),
    };
    let created = state
        .sites
        .create(&new_site)
        .await
        .map_err(map_site_storage_error)?;
    state
        .events
        .publish(Event::site_updated(created.id, created.domain.clone()));
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

/// `GET /api/v1/sites/{id}`
pub(crate) async fn get_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<SiteRecord>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    state
        .sites
        .get_by_id(site_id)
        .await
        .map_err(ApiError::internal)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("站点不存在"))
}

/// `PATCH /api/v1/sites/{id}`
pub(crate) async fn patch_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<SitePatchRequest>, JsonRejection>,
) -> Result<Json<SiteRecord>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let patch = SitePatch {
        name: request.name.as_deref().map(validate_name).transpose()?,
        domain: request.domain.as_deref().map(validate_domain).transpose()?,
        url: request.url.as_deref().map(validate_url).transpose()?,
        priority: request.priority.map(validate_priority).transpose()?,
        rss: validate_patch_text(request.rss, "rss", MAX_RSS_BYTES, true)?,
        cookie: validate_patch_text(request.cookie, "cookie", MAX_COOKIE_BYTES, true)?,
        ua: validate_patch_text(request.ua, "ua", MAX_UA_BYTES, true)?,
        apikey: validate_patch_text(request.apikey, "apikey", MAX_CREDENTIAL_BYTES, true)?,
        token: validate_patch_text(request.token, "token", MAX_CREDENTIAL_BYTES, true)?,
        filter: validate_patch_text(request.filter, "filter", MAX_FILTER_BYTES, false)?,
        note: match request.note {
            Some(value) => Some(validate_note(value)?),
            None => None,
        },
        limit_interval: match request.limit_interval {
            Some(value) => Some(value.map(validate_limit_interval).transpose()?),
            None => None,
        },
        limit_count: match request.limit_count {
            Some(value) => Some(value.map(validate_limit_count).transpose()?),
            None => None,
        },
        limit_seconds: match request.limit_seconds {
            Some(value) => Some(value.map(validate_limit_seconds).transpose()?),
            None => None,
        },
        timeout: request.timeout.map(validate_timeout).transpose()?,
        is_active: request.is_active,
    };
    let updated = state
        .sites
        .update(site_id, &patch)
        .await
        .map_err(map_site_storage_error)?
        .ok_or_else(|| ApiError::not_found("站点不存在"))?;
    state.http.evict_site(updated.id);
    state
        .events
        .publish(Event::site_updated(updated.id, updated.domain.clone()));
    Ok(Json(updated))
}

/// `DELETE /api/v1/sites/{id}`
pub(crate) async fn delete_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let existing = state
        .sites
        .get_by_id(site_id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("站点不存在"))?;
    let removed = state
        .sites
        .delete(site_id)
        .await
        .map_err(ApiError::internal)?;
    if !removed {
        return Err(ApiError::not_found("站点不存在"));
    }
    state.http.evict_site(site_id);
    state
        .events
        .publish(Event::site_deleted(existing.id, existing.domain));
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `PUT /api/v1/sites/priorities`
pub(crate) async fn update_priorities(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
    payload: Result<Json<Vec<SitePriorityUpdate>>, JsonRejection>,
) -> Result<Response, ApiError> {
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
        pairs.push((update.id, validate_priority(update.priority)?));
    }
    let existing = state.sites.list_all().await.map_err(ApiError::internal)?;
    let domains: std::collections::HashMap<i64, String> = existing
        .into_iter()
        .map(|site| (site.id, site.domain))
        .collect();
    let updated_ids = state
        .sites
        .update_priorities(&pairs)
        .await
        .map_err(ApiError::internal)?;
    for id in updated_ids {
        state.http.evict_site(id);
        let domain = domains.get(&id).cloned().unwrap_or_default();
        state.events.publish(Event::site_updated(id, domain));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `PUT /api/v1/sites/{id}/cookie`
pub(crate) async fn set_cookie(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
    payload: Result<Json<SiteCookieRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let cookie = request.cookie.as_deref().unwrap_or("").trim();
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
        return Err(field_error("body", "cookie", "cookie 不能包含控制字符"));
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
    state.http.evict_site(site_id);
    if let Some(site) = state
        .sites
        .get_by_id(site_id)
        .await
        .map_err(ApiError::internal)?
    {
        state
            .events
            .publish(Event::site_updated(site.id, site.domain));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /api/v1/sites/{id}/test`
pub(crate) async fn test_site(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<Value>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let result = state
        .search
        .test_site(site_id)
        .await
        .map_err(map_search_error)?;
    Ok(Json(json!({
        "ok": result.ok,
        "status_code": result.status,
        "elapsed_ms": result.elapsed_ms,
        "message": result.message,
    })))
}

/// `GET /api/v1/sites/{id}/resources`
pub(crate) async fn site_resources(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<SiteResourcesQuery>, QueryRejection>,
) -> Result<Json<Page<omni_engine::TorrentInfo>>, ApiError> {
    let site_id = parse_site_id_path(path)?;
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let keyword = parse_query_text(query.keyword.as_deref(), "keyword", MAX_KEYWORD_BYTES)?;
    let cat = parse_query_text(query.cat.as_deref(), "cat", MAX_CAT_BYTES)?;
    let media_type = parse_media_type_input(query.media_type.as_deref(), "media_type")?;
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
            media_type,
            cat.as_deref(),
            page - 1,
        )
        .await
        .map_err(map_search_error)?;
    let total = u64::try_from(torrents.len()).unwrap_or(u64::MAX);
    let items = torrents
        .into_iter()
        .take(usize::try_from(page_size).unwrap_or(usize::MAX))
        .collect();
    Ok(Json(Page::new(items, total, page, page_size)))
}

/// `POST /api/v1/sites/cookiecloud/sync`
pub(crate) async fn cookiecloud_sync(
    State(state): State<AppState>,
    _admin: Superuser,
    _query: EmptyQuery,
) -> Result<Json<Value>, ApiError> {
    let config = load_cookiecloud_config(&state).await?;
    let client = CookieCloudClient::new(state.http.clone());
    let sync = client
        .fetch(&config, current_timestamp()?)
        .await
        .map_err(|error| {
            if matches!(error, omni_clients::ClientError::Config(_)) {
                ApiError::bad_request("cookiecloud_invalid_config", "CookieCloud 配置不合法")
            } else {
                ApiError::bad_gateway("cookiecloud_sync_failed", "CookieCloud 同步失败")
            }
        })?;
    let domain_count = sync.cookies.len();
    let updated_ids = state
        .sites
        .sync_cookies_by_domain(&sync.cookies)
        .await
        .map_err(ApiError::internal)?;
    let updated_sites = updated_ids.len();
    for site_id in updated_ids {
        if let Ok(Some(site)) = state.sites.get_by_id(site_id).await {
            state
                .events
                .publish(Event::site_updated(site.id, site.domain));
        }
    }
    let message = format!(
        "同步完成：更新 {updated_sites} 个站点（处理 {domain_count} 个域名，跳过过期 {}、黑名单 {}、Cloudflare {}）",
        sync.skipped_expired, sync.skipped_blacklisted, sync.skipped_cloudflare
    );
    Ok(Json(json!({
        "message": message,
        "updated_sites": updated_sites,
        "domain_count": domain_count,
        "skipped_expired": sync.skipped_expired,
        "skipped_blacklisted": sync.skipped_blacklisted,
        "skipped_cloudflare": sync.skipped_cloudflare,
    })))
}

/// `GET /api/v1/sites/statistics`
pub(crate) async fn list_statistics(
    State(state): State<AppState>,
    _admin: Superuser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<SiteStatisticRecord>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let (items, total) = state
        .site_stats
        .list_page(page, page_size)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(Page::new(items, total, page, page_size)))
}

/// `GET /api/v1/sites/statistics/{domain}`
pub(crate) async fn get_statistics(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<String>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<SiteStatisticRecord>, ApiError> {
    let Path(raw_domain) = path.map_err(|_| path_rejection())?;
    let domain = normalize_domain(&raw_domain);
    if domain.is_empty() || domain.len() > MAX_DOMAIN_BYTES {
        return Err(field_error("path", "domain", "domain 不合法"));
    }
    state
        .site_stats
        .get_by_domain(&domain)
        .await
        .map_err(ApiError::internal)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("站点统计不存在"))
}

async fn load_cookiecloud_config(state: &AppState) -> Result<CookieCloudConfig, ApiError> {
    let host = setting_string(state, "cookiecloud.host", "OMNIPILOT_COOKIECLOUD_HOST").await;
    let key = setting_string(state, "cookiecloud.key", "OMNIPILOT_COOKIECLOUD_KEY").await;
    let password = setting_string(
        state,
        "cookiecloud.password",
        "OMNIPILOT_COOKIECLOUD_PASSWORD",
    )
    .await;
    let blacklist_raw = setting_value(state, "cookiecloud.blacklist")
        .await
        .or_else(|| {
            std::env::var("OMNIPILOT_COOKIECLOUD_BLACKLIST")
                .ok()
                .map(Value::String)
        });
    let (Some(host), Some(key), Some(password)) = (host, key, password) else {
        return Err(ApiError::bad_request(
            "cookiecloud_not_configured",
            "CookieCloud 配置不完整",
        ));
    };
    validate_site_url(&host).map_err(|_| {
        ApiError::bad_request("cookiecloud_invalid_config", "CookieCloud host 不合法")
    })?;
    if key.is_empty() || password.is_empty() {
        return Err(ApiError::bad_request(
            "cookiecloud_not_configured",
            "CookieCloud 配置不完整",
        ));
    }
    let blacklist = parse_blacklist(blacklist_raw);
    Ok(CookieCloudConfig {
        host,
        key,
        password,
        blacklist,
    })
}

async fn setting_value(state: &AppState, key: &str) -> Option<Value> {
    get_setting_cached(state, key).await.ok().flatten()
}

async fn setting_string(state: &AppState, key: &str, env_key: &str) -> Option<String> {
    match setting_value(state, key).await {
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => std::env::var(env_key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
    }
}

fn parse_blacklist(value: Option<Value>) -> Vec<String> {
    let mut entries = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed.len() <= MAX_DOMAIN_BYTES && entries.len() < 64 {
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

fn validate_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_SITE_NAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("name 长度须为 1 至 {MAX_SITE_NAME_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "name", "name 不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn validate_domain(raw: &str) -> Result<String, ApiError> {
    let domain = normalize_domain(raw);
    if domain.is_empty() || domain.len() > MAX_DOMAIN_BYTES {
        return Err(field_error("body", "domain", "domain 不合法"));
    }
    if domain.chars().any(char::is_control) || domain.contains('/') {
        return Err(field_error("body", "domain", "domain 不合法"));
    }
    Ok(domain)
}

fn validate_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SITE_URL_BYTES {
        return Err(field_error(
            "body",
            "url",
            "url 不能为空且不能超过 2048 字节",
        ));
    }
    validate_site_url(trimmed).map_err(|_| field_error("body", "url", "url 不合法"))?;
    Ok(trimmed.to_owned())
}

fn validate_optional_text(
    raw: Option<&str>,
    field: &str,
    max_bytes: usize,
    reject_control: bool,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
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

fn validate_patch_text(
    value: Option<Option<String>>,
    field: &str,
    max_bytes: usize,
    reject_control: bool,
) -> Result<Option<Option<String>>, ApiError> {
    match value {
        None => Ok(None),
        Some(value) => {
            validate_optional_text(value.as_deref(), field, max_bytes, reject_control).map(Some)
        }
    }
}

fn validate_priority(value: i64) -> Result<i64, ApiError> {
    if !(0..=MAX_SITE_PRIORITY).contains(&value) {
        return Err(field_error(
            "body",
            "priority",
            format!("priority 必须在 0 至 {MAX_SITE_PRIORITY} 之间"),
        ));
    }
    Ok(value)
}

fn validate_timeout(value: i64) -> Result<i64, ApiError> {
    if !(MIN_SITE_TIMEOUT..=MAX_SITE_TIMEOUT).contains(&value) {
        return Err(field_error(
            "body",
            "timeout",
            format!("timeout 必须在 {MIN_SITE_TIMEOUT} 至 {MAX_SITE_TIMEOUT} 秒之间"),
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
    let encoded = serde_json::to_vec(&value).map_err(ApiError::internal)?;
    if encoded.len() > MAX_NOTE_BYTES {
        return Err(field_error("body", "note", "note 不能超过 16384 字节"));
    }
    Ok(Some(value))
}

fn map_site_storage_error(error: StorageError) -> ApiError {
    match error {
        StorageError::SiteDomainConflict(domain) => {
            ApiError::conflict("site_domain_conflict", format!("站点域名已存在: {domain}"))
        }
        StorageError::InvalidData(message) => {
            ApiError::field("body", "value", message, "value_error")
        }
        other => ApiError::internal(other),
    }
}
