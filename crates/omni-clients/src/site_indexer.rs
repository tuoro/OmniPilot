//! 站点索引器：NexusPHP HTML、RSS/Atom/Torznab 与 JSON API 解析。
//!
//! 解析函数（[`parse_nexusphp_html`]、[`parse_feed_xml`]、[`parse_json_torrents`]、
//! [`parse_size_bytes`]）都是纯函数，便于单测；[`SiteIndexer`] 负责按
//! `site.note` 的 `schema`/`type` 与响应内容选择解析器、构造 URL、调用
//! [`HttpClient::site_get`]，并为每次成功/失败记录一条站点统计。

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{
    Attribute, ExpandedName, LocalName, Namespace, ParseOpts, QualName, parse_document,
};
use omni_storage::{SiteRecord, SiteStatisticRepo};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use scraper::{ElementRef, Html, Selector};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use url::Url;

use crate::error::ClientError;
use crate::http::{HttpClient, SiteHttpRequest};
use crate::site_control::SiteRateLimits;
use crate::url_safety::{resolve_site_url, same_origin_or_standard_upgrade, validate_site_url};

/// 单页最多返回的种子数量。
pub const MAX_TORRENTS_PER_SITE_PAGE: usize = 500;

/// 标题最大字符数。
const MAX_TITLE_CHARS: usize = 8192;
/// 描述最大字符数。
const MAX_DESCRIPTION_CHARS: usize = 8192;
/// 单个标签最大字符数。
const MAX_LABEL_CHARS: usize = 64;
/// 单条种子最多保留的标签数量。
const MAX_LABELS: usize = 32;
/// 发布时间最大字符数。
const MAX_PUBDATE_CHARS: usize = 128;
/// 促销标签缓冲的最大字节数（按字节硬限，达到即停止遍历）。
const MAX_PROMO_CHARS: usize = 256;
/// 单个链接允许的最大长度（超长链接直接丢弃而不是截断成坏 URL）。
const MAX_URL_CHARS: usize = 8192;
/// XML 文本捕获缓冲的最大字符数（避免超大字段无界占用内存）。
const MAX_CAPTURE_CHARS: usize = 16384;
/// HTML 预扫描允许的最大标签节点数（超过则不构建 DOM）。
const MAX_HTML_NODES: usize = 100_000;
/// HTML 预扫描允许的最大嵌套深度（2000 层嵌套的正常页面可通过）。
const MAX_HTML_DEPTH: usize = 4096;
/// `element_text` 收集文本时的硬字节上限。
const MAX_ELEMENT_TEXT_BYTES: usize = 2048;
/// Feed XML 允许的最大嵌套深度。
const MAX_FEED_DEPTH: usize = 64;
/// 单条 feed item 允许的捕获（字段）总数。
const MAX_FEED_CAPTURES: usize = 64;
/// 单个 XML 标签允许的最大属性数量。
const MAX_FEED_ATTRIBUTES: usize = 64;
/// HTML 单个标签允许的最大属性数量。
const MAX_HTML_ATTRIBUTES_PER_TAG: usize = 64;
/// HTML 整页允许的最大属性总数。
const MAX_HTML_ATTRIBUTES_TOTAL: usize = 100_000;
/// JSON 允许的最大容器嵌套深度。
const MAX_JSON_DEPTH: usize = 64;
/// 单个 JSON 对象允许的最大 key 数量。
const MAX_JSON_OBJECT_KEYS: usize = 512;
/// 单次 JSON 反序列化允许保留的全局节点总数。
const MAX_JSON_NODES: usize = 20_000;
/// 单次 JSON 反序列化允许的全局估算字节预算。
const MAX_JSON_ESTIMATED_BYTES: usize = 8 * 1024 * 1024;
/// 每个保留 JSON 节点的固定估算开销。
const JSON_NODE_OVERHEAD_BYTES: usize = 32;

/// 解析后的单条种子信息。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedTorrent {
    /// 标题。
    pub title: String,
    /// 副标题 / 描述。
    pub description: String,
    /// 下载地址（`http`/`https`）或合法的 `magnet:?` 链接。
    pub enclosure: Option<String>,
    /// 详情页地址。
    pub page_url: Option<String>,
    /// 体积（字节）。
    pub size: u64,
    /// 做种数。
    pub seeders: u32,
    /// 下载数（leechers / peers）。
    pub peers: u32,
    /// 完成数。
    pub grabs: u32,
    /// 发布时间文本（原样保留，由上层解析）。
    pub pubdate: Option<String>,
    /// 上传倍率。
    pub uploadvolumefactor: Option<f64>,
    /// 下载倍率。
    pub downloadvolumefactor: Option<f64>,
    /// 是否计入 H&R。
    pub hit_and_run: bool,
    /// IMDb ID（`tt` + 7..=10 位数字）。
    pub imdbid: Option<String>,
    /// 标签 / 分类。
    pub labels: Vec<String>,
    /// 促销原始标签（如 `2xFree`、`50%`、`2xUp`）。
    pub volume_factor: Option<String>,
}

/// 一页解析结果。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedSitePage {
    /// 解析出的种子列表（最多 [`MAX_TORRENTS_PER_SITE_PAGE`] 条）。
    pub items: Vec<ParsedTorrent>,
    /// 请求的页码（0 起始；纯解析函数固定为 0，由 [`SiteIndexer`] 覆盖）。
    pub page: u32,
    /// 是否可能还有后续页（存在分页链接、分页元数据或发生了截断）。
    pub can_continue: bool,
    /// 是否因达到 500 条上限而丢弃了后续条目。
    pub truncated: bool,
}

/// 站点连通性测试结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteTestResult {
    /// 站点是否可用（未登录/登录跳转/请求失败均为 `false`）。
    pub ok: bool,
    /// 人类可读的结果说明（不含凭据）。
    pub message: String,
    /// HTTP 状态码（请求未得到响应时为 `None`）。
    pub status: Option<u16>,
    /// 本次测试耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 站点索引器：按站点配置抓取并解析搜索/浏览页面，同时记录站点统计。
#[derive(Clone)]
pub struct SiteIndexer {
    http: HttpClient,
    stats: SiteStatisticRepo,
}

impl SiteIndexer {
    /// 使用共享 HTTP 客户端与站点统计仓储创建索引器。
    pub fn new(http: HttpClient, stats: SiteStatisticRepo) -> Self {
        Self { http, stats }
    }

    /// 返回内部使用的 HTTP 客户端。
    #[must_use]
    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    /// 按关键词搜索站点的一页结果。
    ///
    /// `page` 为 0 起始页码；`mtype` 仅在站点 `search_path` 模板含 `{mtype}`
    /// 时参与 URL 构造。
    pub async fn fetch_search(
        &self,
        site: &SiteRecord,
        keyword: &str,
        mtype: Option<&str>,
        page: u32,
    ) -> Result<ParsedSitePage, ClientError> {
        self.fetch_page(site, Some(keyword), mtype, None, page)
            .await
    }

    /// 浏览站点的一页结果（关键词可选）。
    ///
    /// `page` 为 0 起始页码；`cat` / `mtype` 仅在站点 `search_path` 模板含
    /// `{cat}` / `{mtype}` 时参与 URL 构造。
    pub async fn fetch_browse(
        &self,
        site: &SiteRecord,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<ParsedSitePage, ClientError> {
        self.fetch_page(site, keyword, mtype, cat, page).await
    }

    /// 按关键词搜索站点的一页结果，但**不写入**站点统计。
    ///
    /// 供引擎在自身超时包装之外统一调用 `SiteStatisticRepo::record_outcome`
    /// 时使用，避免超时/失败被重复记账。行为与 [`Self::fetch_search`] 相同。
    pub async fn fetch_search_without_stats(
        &self,
        site: &SiteRecord,
        keyword: &str,
        mtype: Option<&str>,
        page: u32,
    ) -> Result<ParsedSitePage, ClientError> {
        self.fetch_page_inner(site, Some(keyword), mtype, None, page)
            .await
    }

    /// 浏览站点的一页结果，但**不写入**站点统计。
    ///
    /// 供引擎在自身超时包装之外统一调用 `SiteStatisticRepo::record_outcome`
    /// 时使用，避免超时/失败被重复记账。行为与 [`Self::fetch_browse`] 相同。
    pub async fn fetch_browse_without_stats(
        &self,
        site: &SiteRecord,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<ParsedSitePage, ClientError> {
        self.fetch_page_inner(site, keyword, mtype, cat, page).await
    }

    /// 测试站点连通性：GET `site.url`，识别登录跳转与登录页标记。
    ///
    /// 请求成功、HTTP 失败与解析/配置失败都会记录一条站点统计；本地熔断
    /// （`CircuitOpen`）或本地限流等待（`RateLimited`）不计入统计。
    pub async fn test_site(&self, site: &SiteRecord) -> SiteTestResult {
        let started = Instant::now();
        let outcome = self.test_site_inner(site).await;
        let elapsed_ms = elapsed_millis(started);
        let result = SiteTestResult {
            ok: outcome.ok,
            message: outcome.message,
            status: outcome.status,
            elapsed_ms,
        };
        if outcome.record_stat {
            let _ = self
                .stats
                .record_outcome(&site.domain, result.ok, elapsed_ms)
                .await;
        }
        result
    }

    async fn fetch_page(
        &self,
        site: &SiteRecord,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<ParsedSitePage, ClientError> {
        let started = Instant::now();
        let result = self.fetch_page_inner(site, keyword, mtype, cat, page).await;
        let elapsed_ms = elapsed_millis(started);
        let _ = self
            .stats
            .record_outcome(&site.domain, result.is_ok(), elapsed_ms)
            .await;
        result
    }

    async fn fetch_page_inner(
        &self,
        site: &SiteRecord,
        keyword: Option<&str>,
        mtype: Option<&str>,
        cat: Option<&str>,
        page: u32,
    ) -> Result<ParsedSitePage, ClientError> {
        let note = site.note.as_ref().filter(|value| value.is_object());
        let schema = note
            .and_then(|value| value.get("schema").or_else(|| value.get("type")))
            .and_then(Value::as_str)
            .map(|schema| schema.trim().to_ascii_lowercase());
        let explicit_kind = schema.as_deref().and_then(PageKind::from_schema);
        let use_rss = note
            .and_then(|value| value.get("use_rss"))
            .and_then(Value::as_bool);
        let has_mapping = note
            .and_then(|value| value.get("mapping"))
            .is_some_and(Value::is_object);
        let has_selectors = note
            .and_then(|value| value.get("selectors"))
            .is_some_and(Value::is_object);
        let rss_configured = site
            .rss
            .as_deref()
            .is_some_and(|rss| !rss.trim().is_empty());
        let build_kind = explicit_kind.unwrap_or_else(|| {
            if use_rss == Some(true) {
                PageKind::Feed
            } else if has_mapping {
                PageKind::Json
            } else if has_selectors {
                PageKind::Html
            } else if rss_configured && use_rss != Some(false) {
                PageKind::Feed
            } else {
                PageKind::Html
            }
        });
        let url = build_page_url(site, build_kind, keyword, mtype, cat, page, note)?;
        let mut secrets = site_secrets(site);
        collect_url_secrets(url.as_str(), &mut secrets);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let timeout = Duration::from_secs(u64::try_from(site.timeout.clamp(3, 60)).unwrap_or(3));
        let limits = SiteRateLimits::from_site(site);
        let request = SiteHttpRequest {
            site_id: site.id,
            url: &url,
            cookie: site.cookie.as_deref(),
            user_agent: site.ua.as_deref(),
            apikey: site.apikey.as_deref(),
            token: site.token.as_deref(),
            extra_headers: &[],
            timeout,
            limits,
            secrets: &secret_refs,
        };
        self.http
            .site_get_with(request, |response| {
                if !(200..300).contains(&response.status) {
                    return Err(ClientError::Status {
                        status: response.status,
                        message: format!("site returned HTTP {}", response.status),
                    });
                }
                let kind = explicit_kind.unwrap_or_else(|| {
                    sniff_page_kind(response.content_type.as_deref(), &response.body)
                });
                let mut parsed = match kind {
                    PageKind::Html => {
                        let body = String::from_utf8_lossy(&response.body);
                        parse_nexusphp_html(&body, &response.final_url, site.note.as_ref())?
                    }
                    PageKind::Feed => parse_feed_xml(&response.body, &response.final_url)?,
                    PageKind::Json => parse_json_torrents_streaming(
                        &response.body,
                        &response.final_url,
                        site.note.as_ref(),
                    )?,
                };
                parsed.page = page;
                Ok(parsed)
            })
            .await
    }

    async fn test_site_inner(&self, site: &SiteRecord) -> SiteTestOutcome {
        let secrets = site_secrets(site);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let url = match validate_site_url(&site.url) {
            Ok(url) => url,
            Err(error) => {
                let error = error.redact_secrets(&secret_refs);
                return SiteTestOutcome::failure(error.to_string(), None, true);
            }
        };
        let timeout = Duration::from_secs(u64::try_from(site.timeout.clamp(3, 60)).unwrap_or(3));
        let limits = SiteRateLimits::from_site(site);
        let response = match self
            .http
            .site_get(SiteHttpRequest {
                site_id: site.id,
                url: &url,
                cookie: site.cookie.as_deref(),
                user_agent: site.ua.as_deref(),
                apikey: site.apikey.as_deref(),
                token: site.token.as_deref(),
                extra_headers: &[],
                timeout,
                limits,
                secrets: &secret_refs,
            })
            .await
        {
            Ok(response) => response,
            Err(error) => {
                let status = error_status(&error);
                let record_stat = !matches!(
                    error,
                    ClientError::CircuitOpen(_) | ClientError::RateLimited { .. }
                );
                let error = error.redact_secrets(&secret_refs);
                return SiteTestOutcome::failure(error.to_string(), status, record_stat);
            }
        };
        let status = Some(response.status);
        let path = response.final_url.path().to_ascii_lowercase();
        if path.contains("login") || path.contains("signin") || path.contains("sign-in") {
            return SiteTestOutcome::failure(
                "站点重定向至登录页，请检查 Cookie".to_owned(),
                status,
                true,
            );
        }
        let body = String::from_utf8_lossy(&response.body);
        let lower = body.to_ascii_lowercase();
        let markers = [
            "you are not logged in",
            "not logged in",
            "请先登录",
            "请登录",
            "login required",
            "please sign in",
        ];
        if markers.iter().any(|marker| lower.contains(marker)) {
            return SiteTestOutcome::failure("login required".to_owned(), status, true);
        }
        let cookie_set = site
            .cookie
            .as_deref()
            .is_some_and(|cookie| !cookie.trim().is_empty());
        if cookie_set && looks_like_login_form(&lower) {
            return SiteTestOutcome::failure(
                "login required (login form detected)".to_owned(),
                status,
                true,
            );
        }
        SiteTestOutcome {
            ok: true,
            message: format!("site reachable (HTTP {})", response.status),
            status,
            record_stat: true,
        }
    }
}

/// `test_site` 的内部结果；`record_stat` 为 false 表示本地熔断/限流等待，
/// 不应记入站点统计。
struct SiteTestOutcome {
    ok: bool,
    message: String,
    status: Option<u16>,
    record_stat: bool,
}

impl SiteTestOutcome {
    fn failure(message: String, status: Option<u16>, record_stat: bool) -> Self {
        Self {
            ok: false,
            message,
            status,
            record_stat,
        }
    }
}

/// 页面解析类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageKind {
    /// NexusPHP 风格 HTML 表格。
    Html,
    /// RSS 2.0 / Atom / Torznab XML。
    Feed,
    /// Unit3D / Gazelle / 自定义映射 JSON。
    Json,
}

impl PageKind {
    fn from_schema(schema: &str) -> Option<Self> {
        match schema {
            "nexusphp" | "html" => Some(Self::Html),
            "rss" | "torznab" | "atom" | "feed" => Some(Self::Feed),
            "unit3d" | "gazelle" | "json" => Some(Self::Json),
            _ => None,
        }
    }
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

const COMMON_PATH_SEGMENTS: &[&str] = &[
    "api",
    "ajax",
    "ajax.php",
    "api.php",
    "browse",
    "browse.php",
    "search",
    "search.php",
    "torrents",
    "torrents.php",
    "torrent",
    "details",
    "details.php",
    "download",
    "download.php",
    "index",
    "index.php",
    "index.html",
    "home",
    "rss",
    "feed",
    "atom",
    "xml",
    "json",
    "php",
    "static",
    "assets",
    "images",
    "img",
    "css",
    "js",
    "www",
    "v1",
    "v2",
    "v3",
    "get",
    "list",
    "data",
    "user",
    "users",
    "u",
    "t",
    "c",
    "p",
    "page",
    "pages",
    "cat",
    "category",
    "categories",
    "movies",
    "movie",
    "tv",
    "music",
    "game",
    "games",
    "software",
    "books",
    "book",
    "forum",
    "forums",
    "forums.php",
    "upload",
    "upload.php",
    "login",
    "login.php",
    "signin",
    "signin.php",
    "signup",
    "signup.php",
    "register",
    "logout",
    "redirect",
    "error",
    "not-logged",
    "auth-form",
    "auth",
    "usercp.php",
    "messages.php",
    "stats",
    "top",
    "tags",
    "tag",
    "my",
    "account",
    "profile",
    "settings",
    "admin",
    "robots.txt",
    "favicon.ico",
];

/// 登记一个凭据值：跳过空值、模板占位符（`{keyword}` 等）与控制字符。
fn push_secret(secrets: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('{')
        || trimmed.contains('}')
        || trimmed.chars().any(char::is_control)
    {
        return;
    }
    if !secrets.iter().any(|existing| existing == trimmed) {
        secrets.push(trimmed.to_owned());
    }
}

/// 登记路径段中的一个候选（key 或 value）：跳过模板占位符、常见固定词与纯数字 ID。
fn push_path_candidate(secrets: &mut Vec<String>, raw_candidate: &str) {
    let candidate = raw_candidate.trim();
    if candidate.is_empty()
        || candidate.contains('{')
        || candidate.contains('}')
        || candidate.chars().any(char::is_whitespace)
        || candidate.chars().any(char::is_control)
    {
        return;
    }
    let lower = candidate.to_ascii_lowercase();
    if COMMON_PATH_SEGMENTS.contains(&lower.as_str()) {
        return;
    }
    if candidate
        .chars()
        .all(|character| character.is_ascii_digit())
    {
        return;
    }
    push_secret(secrets, candidate);
}

/// 登记 URL 路径段：跳过模板占位符、常见固定词与纯数字 ID，保留疑似密钥段。
///
/// 路径段可能内嵌 `token=SECRET` 或 `token=SECRET%34%32` 形式的凭据；解析
/// `form_urlencoded` 键值对后同时登记 key 与非空 value（值会先做百分号解码），
/// 避免只登记 `token` 而漏掉真正的秘密值。
fn push_path_secret(secrets: &mut Vec<String>, raw_segment: &str) {
    let trimmed = raw_segment.trim();
    if trimmed.is_empty()
        || trimmed.contains('{')
        || trimmed.contains('}')
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.chars().any(char::is_control)
    {
        return;
    }
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(trimmed.as_bytes())
        .into_owned()
        .collect();
    if pairs.is_empty() {
        push_path_candidate(secrets, trimmed);
        return;
    }
    for (key, value) in pairs {
        push_path_candidate(secrets, &key);
        if !value.is_empty() {
            push_path_candidate(secrets, &value);
        }
    }
}

/// 明显非凭据的 query 参数名：即使值较长也不登记为精确 secret。
const NON_SECRET_QUERY_KEYS: [&str; 12] = [
    "page", "search", "q", "keyword", "cat", "sort", "order", "type", "limit", "offset", "start",
    "count",
];

/// 敏感 query 参数名标记：非空且长度 ≥ 4 的值继续严格登记。
const SENSITIVE_QUERY_KEY_MARKERS: [&str; 11] = [
    "passkey", "apikey", "api_key", "token", "key", "secret", "auth", "sign", "cookie", "session",
    "uid",
];

/// 仅把真正像凭据的 query 参数值登记为精确 secret：
/// * 明显非凭据参数名直接跳过；
/// * 敏感参数名：值长度 ≥ 4 字节即登记（包括数字型 uid 等）；
/// * 其它参数名：仅登记长度 ≥ 8 字节且非纯数字的值。
fn register_query_secret(secrets: &mut Vec<String>, key: &str, value: &str) {
    let key_lower = key.trim().to_ascii_lowercase();
    let value = value.trim();
    if value.is_empty() || NON_SECRET_QUERY_KEYS.contains(&key_lower.as_str()) {
        return;
    }
    let sensitive = SENSITIVE_QUERY_KEY_MARKERS
        .iter()
        .any(|marker| key_lower.contains(marker));
    if sensitive {
        if value.len() >= 4 {
            push_secret(secrets, value);
        }
        return;
    }
    if value.len() >= 8 && !value.bytes().all(|byte| byte.is_ascii_digit()) {
        push_secret(secrets, value);
    }
}

/// 从 URL/模板字符串中提取全部非空 query 参数值与疑似密钥的路径段。
fn collect_url_secrets(raw: &str, secrets: &mut Vec<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some((_, rest)) = trimmed.split_once('?') {
        let query = rest.split('#').next().unwrap_or(rest);
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            register_query_secret(secrets, &key, &value);
        }
    }
    let path_part = match trimmed.find("://") {
        Some(scheme_end) => {
            let rest = &trimmed[scheme_end + 3..];
            match rest.find(['/', '?', '#']) {
                Some(offset) if rest.as_bytes()[offset] == b'/' => &rest[offset..],
                _ => "",
            }
        }
        None => trimmed,
    };
    let path = path_part.split(['?', '#']).next().unwrap_or(path_part);
    for segment in path.split('/') {
        push_path_secret(secrets, segment);
    }
}

fn site_secrets(site: &SiteRecord) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    for value in [
        site.cookie.as_deref(),
        site.apikey.as_deref(),
        site.token.as_deref(),
        site.rss.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        push_secret(&mut secrets, value);
    }
    if let Some(rss) = site.rss.as_deref() {
        collect_url_secrets(rss, &mut secrets);
    }
    if let Some(note) = site.note.as_ref() {
        if let Some(search_path) = note.get("search_path").and_then(Value::as_str) {
            collect_url_secrets(search_path, &mut secrets);
        }
    }
    collect_url_secrets(&site.url, &mut secrets);
    secrets
}

fn error_status(error: &ClientError) -> Option<u16> {
    match error {
        ClientError::Status { status, .. } => Some(*status),
        ClientError::NotFound(_) => Some(404),
        _ => None,
    }
}

fn looks_like_login_form(lower: &str) -> bool {
    lower.contains("<form")
        && (lower.contains("type=\"password\"")
            || lower.contains("type='password'")
            || lower.contains("name=\"password\"")
            || lower.contains("name='password'")
            || lower.contains("login.php")
            || lower.contains("action=\"/login")
            || lower.contains("action='/login"))
}

fn sniff_page_kind(content_type: Option<&str>, body: &[u8]) -> PageKind {
    if let Some(content_type) = content_type {
        let content_type = content_type.to_ascii_lowercase();
        if content_type.contains("json") {
            return PageKind::Json;
        }
        if content_type.contains("xml")
            || content_type.contains("rss")
            || content_type.contains("atom")
        {
            return PageKind::Feed;
        }
    }
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return PageKind::Json;
    }
    let head: String = trimmed.chars().take(512).collect();
    let head = head.to_ascii_lowercase();
    if head.starts_with("<?xml")
        || head.contains("<rss")
        || head.contains("<feed")
        || head.contains("<rdf")
    {
        return PageKind::Feed;
    }
    PageKind::Html
}

/// 拒绝把 `.` / `..`、路径分隔符或编码分隔符放进 `search_path` 的路径段占位符，
/// 防止 URL 规范化后越出模板声明的路径前缀。
fn validate_path_placeholder(template: &str, name: &str, value: &str) -> Result<(), ClientError> {
    let path_part = template.split(['?', '#']).next().unwrap_or(template);
    let placeholder = format!("{{{name}}}");
    if !path_part.contains(&placeholder) {
        return Ok(());
    }
    let trimmed = value.trim();
    let lowered = trimmed.to_ascii_lowercase();
    let escapes = trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || lowered.contains("%2f")
        || lowered.contains("%5c")
        || lowered.contains("%2e");
    if escapes {
        return Err(ClientError::Config(format!(
            "site search path placeholder {{{name}}} must not escape its path segment"
        )));
    }
    Ok(())
}

fn build_page_url(
    site: &SiteRecord,
    kind: PageKind,
    keyword: Option<&str>,
    mtype: Option<&str>,
    cat: Option<&str>,
    page: u32,
    note: Option<&Value>,
) -> Result<Url, ClientError> {
    let base = validate_site_url(&site.url)?;
    let origin = base.origin().ascii_serialization();
    let template = page_template(site, kind, keyword, note)?;
    let page_base = note_i64(note, "page_base").unwrap_or(1);
    let page_value = i64::from(page).saturating_add(page_base);
    let page_param = note
        .and_then(|value| value.get("page_param"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|param| !param.is_empty())
        .unwrap_or("page");
    let keyword = keyword.unwrap_or_default().trim();
    let cat_value = cat.unwrap_or_default().trim();
    let mtype_value = mtype.unwrap_or_default().trim();
    validate_path_placeholder(&template, "keyword", keyword)?;
    validate_path_placeholder(&template, "cat", cat_value)?;
    validate_path_placeholder(&template, "mtype", mtype_value)?;
    let keyword_encoded = percent_encode(keyword);
    let cat_encoded = percent_encode(cat_value);
    let mtype_encoded = percent_encode(mtype_value);
    let has_page_placeholder = template.contains("{page}");
    let mut text = template
        .replace("{keyword}", &keyword_encoded)
        .replace("{page}", &page_value.to_string())
        .replace("{cat}", &cat_encoded)
        .replace("{mtype}", &mtype_encoded);
    if kind != PageKind::Feed && !has_page_placeholder {
        text = append_query(&text, page_param, &page_value.to_string());
    }
    let absolute = if text.starts_with("http://") || text.starts_with("https://") {
        text
    } else {
        let origin = origin.trim_end_matches('/');
        if text.starts_with('/') {
            format!("{origin}{text}")
        } else {
            format!("{origin}/{text}")
        }
    };
    let parsed = Url::parse(&absolute)
        .map_err(|error| ClientError::Config(format!("invalid site search url: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ClientError::Config(
            "site search url must use http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ClientError::Config(
            "site search url must include a host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ClientError::Config(
            "site search url must not contain userinfo".to_owned(),
        ));
    }
    if !same_origin_or_standard_upgrade(&base, &parsed) {
        return Err(ClientError::Config(
            "site search url must stay on the site origin (only http:80 to https:443 upgrade is allowed)"
                .to_owned(),
        ));
    }
    Ok(parsed)
}

fn page_template(
    site: &SiteRecord,
    kind: PageKind,
    keyword: Option<&str>,
    note: Option<&Value>,
) -> Result<String, ClientError> {
    let search_path = note
        .and_then(|value| value.get("search_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    match kind {
        PageKind::Feed => {
            let rss = site
                .rss
                .as_deref()
                .map(str::trim)
                .filter(|rss| !rss.is_empty())
                .ok_or_else(|| ClientError::Config("site rss url is not configured".to_owned()))?;
            if rss.contains("{keyword}") {
                Ok(rss.to_owned())
            } else if keyword.is_some_and(|keyword| !keyword.trim().is_empty()) {
                Ok(append_query(rss, "t=search&q", "{keyword}"))
            } else {
                Ok(rss.to_owned())
            }
        }
        PageKind::Html => Ok(search_path
            .unwrap_or("/torrents.php?search={keyword}&page={page}")
            .to_owned()),
        PageKind::Json => {
            let schema = note
                .and_then(|value| value.get("schema").or_else(|| value.get("type")))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let default = if schema.eq_ignore_ascii_case("gazelle") {
                "/ajax.php?action=browse&searchstr={keyword}&page={page}"
            } else {
                "/api/torrents?search={keyword}&page={page}&perPage=100"
            };
            Ok(search_path.unwrap_or(default).to_owned())
        }
    }
}

fn note_i64(note: Option<&Value>, key: &str) -> Option<i64> {
    let value = note.and_then(|note| note.get(key))?;
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn append_query(url: &str, key: &str, value: &str) -> String {
    let (head, fragment) = match url.split_once('#') {
        Some((head, fragment)) => (head, Some(fragment)),
        None => (url, None),
    };
    let separator = if head.contains('?') { '&' } else { '?' };
    let mut out = format!("{head}{separator}{key}={value}");
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(*byte));
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{byte:02X}"));
            }
        }
    }
    out
}

fn resolve_http_link(base: &Url, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_CHARS || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let url = resolve_site_url(base, trimmed)?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.as_str().chars().any(char::is_control) {
        return None;
    }
    Some(url.to_string())
}

fn normalize_magnet(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_CHARS || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("magnet:?") {
        return None;
    }
    let prefix = "urn:btih:";
    let query = trimmed.get("magnet:?".len()..)?;
    let has_btih = query.split('&').any(|part| {
        let Some((key, value)) = part.split_once('=') else {
            return false;
        };
        key.eq_ignore_ascii_case("xt")
            && value.len() > prefix.len()
            && value
                .get(..prefix.len())
                .is_some_and(|value_prefix| value_prefix.eq_ignore_ascii_case(prefix))
    });
    has_btih.then(|| trimmed.to_owned())
}

fn accept_enclosure(base: &Url, raw: &str) -> Option<String> {
    normalize_magnet(raw).or_else(|| resolve_http_link(base, raw))
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_owned()
    } else {
        raw.chars().take(max_chars).collect()
    }
}

fn normalize_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn push_label(labels: &mut Vec<String>, raw: &str) {
    if labels.len() >= MAX_LABELS {
        return;
    }
    let label = truncate_chars(&normalize_text(raw), MAX_LABEL_CHARS);
    if label.is_empty() {
        return;
    }
    if !labels.iter().any(|existing| existing == &label) {
        labels.push(label);
    }
}

fn parse_size_value(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(value) = parse_size_bytes(trimmed) {
        return Some(value);
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|character| *character != ',' && *character != '_')
        .collect();
    if let Ok(value) = cleaned.parse::<u64>() {
        return Some(value);
    }
    if let Ok(value) = cleaned.parse::<f64>() {
        if value.is_finite() && value >= 0.0 && value < u64::MAX as f64 {
            return Some(value.round() as u64);
        }
    }
    None
}

fn parse_u32_prefix(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains(':')
        || trimmed.contains('-')
        || trimmed.contains('/')
        || trimmed.to_ascii_lowercase().contains("ago")
    {
        return None;
    }
    let mut digits = String::new();
    for character in trimmed.chars() {
        if character.is_ascii_digit() {
            digits.push(character);
        } else if character == ',' || (digits.is_empty() && character.is_whitespace()) {
            continue;
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    Some(digits.parse::<u32>().unwrap_or(u32::MAX))
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

/// 解析带单位的容量文本（如 `1.5 GB`、`700MiB`）为字节数。
///
/// 支持 `B` / `KB` / `KiB` / `MB` / `MiB` / `GB` / `GiB` / `TB` / `TiB`
/// （以及 `PB` / `PiB` 与 `bytes`）：`KB` 等 SI 单位按 1000 进制，`KiB`
/// 等二进制单位按 1024 进制。扫描文本中第一个合法的「数字 + 单位」片段；
/// 找不到单位或数值溢出时返回 `None`。不接受裸数字与 `1080p` 这类
/// 单字母后缀，避免把标题里的分辨率误判成容量。
#[must_use]
pub fn parse_size_bytes(raw: &str) -> Option<u64> {
    let normalized: String = raw
        .chars()
        .map(|character| {
            if character.is_whitespace() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let bytes = normalized.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index;
        while end < bytes.len()
            && (bytes[end].is_ascii_digit() || bytes[end] == b',' || bytes[end] == b'.')
        {
            end += 1;
        }
        let mut number_end = end;
        while number_end > start && matches!(bytes[number_end - 1], b',' | b'.') {
            number_end -= 1;
        }
        let number: String = normalized[start..number_end]
            .chars()
            .filter(|character| *character != ',')
            .collect();
        let mut unit_start = number_end;
        while unit_start < bytes.len() && bytes[unit_start] == b' ' {
            unit_start += 1;
        }
        let mut unit_end = unit_start;
        while unit_end < bytes.len() && bytes[unit_end].is_ascii_alphabetic() {
            unit_end += 1;
        }
        let unit = &normalized[unit_start..unit_end];
        if let (Ok(value), Some(multiplier)) = (number.parse::<f64>(), size_unit_multiplier(unit)) {
            let total = value * multiplier as f64;
            if total.is_finite() && total >= 0.0 && total < u64::MAX as f64 {
                return Some(total.round() as u64);
            }
        }
        index = end.max(start + 1);
    }
    None
}

fn size_unit_multiplier(unit: &str) -> Option<u64> {
    match unit.to_ascii_lowercase().as_str() {
        "b" | "byte" | "bytes" => Some(1),
        "kb" => Some(1_000),
        "kib" => Some(1024),
        "mb" => Some(1_000_000),
        "mib" => Some(1_048_576),
        "gb" => Some(1_000_000_000),
        "gib" => Some(1_073_741_824),
        "tb" => Some(1_000_000_000_000),
        "tib" => Some(1_099_511_627_776),
        "pb" => Some(1_000_000_000_000_000),
        "pib" => Some(1_125_899_906_842_624),
        _ => None,
    }
}

fn format_factor(value: f64) -> String {
    if (value.fract()).abs() < 1e-9 {
        format!("{}", value.round() as i64)
    } else {
        let text = format!("{value}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn derive_volume_factor(download: Option<f64>, upload: Option<f64>) -> Option<String> {
    let download = download.unwrap_or(1.0);
    let upload = upload.unwrap_or(1.0);
    if (download - 1.0).abs() < 1e-9 && (upload - 1.0).abs() < 1e-9 {
        return None;
    }
    let base = if download.abs() < 1e-9 {
        "Free".to_owned()
    } else if download > 0.0 && download < 1.0 {
        format!("{}%", format_factor(download * 100.0))
    } else {
        String::new()
    };
    let mut out = String::new();
    if upload > 1.0 {
        out.push_str(&format!("{}x", format_factor(upload)));
        if base.is_empty() {
            out.push_str("Up");
        }
    }
    out.push_str(&base);
    if out.is_empty() { None } else { Some(out) }
}

fn finalize_factors(
    download: &mut Option<f64>,
    upload: &mut Option<f64>,
    volume: &mut Option<String>,
) {
    if volume.is_some() {
        return;
    }
    let Some(derived) = derive_volume_factor(*download, *upload) else {
        return;
    };
    *volume = Some(derived);
    if download.is_some() || upload.is_some() {
        *download = Some(download.unwrap_or(1.0));
        *upload = Some(upload.unwrap_or(1.0));
    }
}

#[derive(Debug, Clone, Default)]
struct PromoFactors {
    download: Option<f64>,
    upload: Option<f64>,
    volume: Option<String>,
}

fn find_percent(lower: &str) -> Option<f64> {
    let bytes = lower.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        let mut probe = index;
        while probe < bytes.len() && bytes[probe] == b' ' {
            probe += 1;
        }
        let is_percent = bytes.get(probe) == Some(&b'%')
            || lower
                .get(probe..)
                .is_some_and(|rest| rest.starts_with("pct"));
        if is_percent {
            if let Ok(value) = lower[start..index].parse::<f64>() {
                if value > 0.0 && value <= 100.0 {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn find_multiplier(lower: &str) -> Option<f64> {
    let bytes = lower.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        let is_multiplier = bytes.get(index) == Some(&b'x')
            || lower
                .get(index..)
                .is_some_and(|rest| rest.starts_with("up"));
        if is_multiplier {
            if let Ok(value) = lower[start..index].parse::<f64>() {
                if value > 0.0 && value <= 100.0 {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn parse_promo(raw: &str) -> Option<PromoFactors> {
    let lower = raw.to_ascii_lowercase();
    if lower.trim().is_empty() {
        return None;
    }
    let free = lower.contains("free");
    let percent = find_percent(&lower);
    let multiplier = find_multiplier(&lower);
    if !free && percent.is_none() && multiplier.is_none() {
        return None;
    }
    let mut download = 1.0_f64;
    let mut upload = 1.0_f64;
    let mut volume = String::new();
    if free {
        download = 0.0;
        if let Some(multiplier) = multiplier {
            upload = multiplier;
            volume = format!("{}xFree", format_factor(multiplier));
        } else {
            volume = "Free".to_owned();
        }
    } else if let Some(percent) = percent {
        download = (percent / 100.0).clamp(0.0, 1.0);
        if let Some(multiplier) = multiplier {
            upload = multiplier;
            volume = format!("{}x{}%", format_factor(multiplier), format_factor(percent));
        } else {
            volume = format!("{}%", format_factor(percent));
        }
    } else if let Some(multiplier) = multiplier {
        upload = multiplier;
        volume = if lower.contains("up") {
            format!("{}xUp", format_factor(multiplier))
        } else {
            format!("{}x", format_factor(multiplier))
        };
    }
    Some(PromoFactors {
        download: Some(download),
        upload: Some(upload),
        volume: Some(volume),
    })
}

fn is_promo_token(raw: &str) -> bool {
    let lower: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if lower.is_empty() || lower.len() > 16 {
        return false;
    }
    let valid_chars = lower.chars().all(|character| {
        character.is_ascii_digit()
            || matches!(character, '.' | 'x' | '%' | 'u' | 'p' | 'f' | 'r' | 'e')
    });
    valid_chars
        && (lower == "free"
            || lower.contains('x')
            || lower.contains('%')
            || lower.chars().any(|character| character.is_ascii_digit()))
}

fn parse_factor_text(raw: &str, download: bool) -> Option<f64> {
    let trimmed = raw.trim();
    if let Ok(value) = trimmed.parse::<f64>() {
        if value.is_finite() && value >= 0.0 {
            return Some(value);
        }
    }
    parse_promo(trimmed).and_then(|promo| {
        if download {
            promo.download
        } else {
            promo.upload
        }
    })
}

fn string_flag_factors(raw: &str, freeleech: bool) -> Option<(Option<f64>, Option<f64>)> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || matches!(lower.as_str(), "0" | "false" | "no" | "off") {
        return None;
    }
    if let Some(promo) = parse_promo(raw) {
        return Some((promo.download, promo.upload));
    }
    if parse_bool(raw) == Some(true) {
        return Some(if freeleech {
            (Some(0.0), None)
        } else {
            (None, Some(2.0))
        });
    }
    None
}

fn flag_factors(value: &Value, freeleech: bool) -> Option<(Option<f64>, Option<f64>)> {
    match value {
        Value::Bool(true) => Some(if freeleech {
            (Some(0.0), None)
        } else {
            (None, Some(2.0))
        }),
        Value::Bool(false) => None,
        Value::Number(number) => {
            if number.as_f64().is_some_and(|value| value != 0.0) {
                Some(if freeleech {
                    (Some(0.0), None)
                } else {
                    (None, Some(2.0))
                })
            } else {
                None
            }
        }
        Value::String(text) => string_flag_factors(text, freeleech),
        _ => None,
    }
}

fn extract_imdb(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut index = 0_usize;
    while index + 2 < bytes.len() {
        if (bytes[index] == b't' || bytes[index] == b'T')
            && (bytes[index + 1] == b't' || bytes[index + 1] == b'T')
        {
            let mut mut_end = index + 2;
            while mut_end < bytes.len() && bytes[mut_end].is_ascii_digit() {
                mut_end += 1;
            }
            let digits = mut_end - (index + 2);
            if (7..=10).contains(&digits) {
                return Some(format!("tt{}", &raw[index + 2..mut_end]));
            }
            index = mut_end.max(index + 2);
        } else {
            index += 1;
        }
    }
    None
}

fn normalize_imdb(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(id) = extract_imdb(trimmed) {
        return Some(id);
    }
    let digits = trimmed
        .strip_prefix("tt")
        .or_else(|| trimmed.strip_prefix("TT"))
        .unwrap_or(trimmed);
    if (7..=10).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(format!("tt{digits}"));
    }
    None
}

fn html_to_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for character in raw.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if in_tag => {}
            _ => out.push(character),
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    normalize_text(&decoded)
}

fn promo_from_description(raw: &str, text: &str) -> Option<PromoFactors> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("pro_free")
        || lower.contains("pro_2up")
        || lower.contains("pro_50pct")
        || lower.contains("pro_30pct")
    {
        if let Some(promo) = parse_promo(raw) {
            return Some(promo);
        }
    }
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|character: char| {
            !(character.is_ascii_alphanumeric() || character == '%' || character == '.')
        });
        let strong = trimmed.contains('%') || trimmed.chars().any(|c| c.is_ascii_digit());
        if strong && is_promo_token(trimmed) {
            if let Some(promo) = parse_promo(trimmed) {
                return Some(promo);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// NexusPHP / HTML
// ---------------------------------------------------------------------------

const DEFAULT_ROW_SELECTOR: &str = "table.torrents > tbody > tr, table.torrents > tr";
const DEFAULT_TITLE_SELECTOR: &str = "a[href*='details.php']";
const DEFAULT_DESCRIPTION_SELECTOR: &str = "span.subtitle, .subtitle, .description";
const DEFAULT_ENCLOSURE_SELECTOR: &str = "a[href*='download.php'], a[href^='magnet:']";
const DEFAULT_PAGE_URL_SELECTOR: &str = "a[href*='details.php']";
const DEFAULT_SEEDERS_SELECTOR: &str = "td.seeders, .seeders";
const DEFAULT_PEERS_SELECTOR: &str = "td.peers, td.leechers, .peers, .leechers";
const DEFAULT_GRABS_SELECTOR: &str = "td.grabs, td.snatched, .grabs, .snatched";
const DEFAULT_PUBDATE_SELECTOR: &str = "span.time, td.time, .time, time";
const DEFAULT_PROMO_SELECTOR: &str =
    "img[alt], img[title], [class*='pro_'], [class*='promo'], .promotion, .promo";
const DEFAULT_LABELS_SELECTOR: &str = ".tags a, .tag, .label, .category, a[href*='cat=']";
const DEFAULT_IMDB_SELECTOR: &str = "a[href*='imdb.com/title/tt'], .imdb";
const DEFAULT_CELL_SELECTOR: &str = "td";
const DEFAULT_PAGINATION_SELECTOR: &str = "a[href*='page=']";

#[derive(Debug, Clone, Copy, Default)]
struct CustomFields {
    enclosure: bool,
    size: bool,
}

struct HtmlSelectors {
    row: Selector,
    title: Selector,
    description: Selector,
    enclosure: Selector,
    page_url: Selector,
    size: Selector,
    seeders: Selector,
    peers: Selector,
    grabs: Selector,
    pubdate: Selector,
    promo: Selector,
    labels: Selector,
    imdb: Selector,
    cells: Selector,
    anchors: Selector,
    any: Selector,
    pagination: Selector,
    default_row: bool,
    custom: CustomFields,
}

fn compile_selector(css: &str, key: &str) -> Result<Selector, ClientError> {
    Selector::parse(css).map_err(|error| {
        ClientError::InvalidResponse(format!("invalid css selector for `{key}`: {error}"))
    })
}

impl HtmlSelectors {
    fn from_note(note: Option<&Value>) -> Result<Self, ClientError> {
        let custom = note
            .and_then(|value| value.get("selectors"))
            .and_then(Value::as_object);
        let pick = |key: &str, default: &str| -> Result<(Selector, bool), ClientError> {
            if let Some(css) = custom.and_then(|map| map.get(key)).and_then(Value::as_str) {
                Ok((compile_selector(css, key)?, true))
            } else {
                Ok((compile_selector(default, key)?, false))
            }
        };
        let (row, default_row) = match custom
            .and_then(|map| map.get("row"))
            .and_then(Value::as_str)
        {
            Some(css) => (compile_selector(css, "row")?, false),
            None => (compile_selector(DEFAULT_ROW_SELECTOR, "row")?, true),
        };
        let (title, _) = pick("title", DEFAULT_TITLE_SELECTOR)?;
        let (description, _) = pick("description", DEFAULT_DESCRIPTION_SELECTOR)?;
        let (enclosure, custom_enclosure) = pick("enclosure", DEFAULT_ENCLOSURE_SELECTOR)?;
        let (page_url, _) = pick("page_url", DEFAULT_PAGE_URL_SELECTOR)?;
        let (size, custom_size) = pick("size", DEFAULT_CELL_SELECTOR)?;
        let (seeders, _) = pick("seeders", DEFAULT_SEEDERS_SELECTOR)?;
        let (peers, _) = pick("peers", DEFAULT_PEERS_SELECTOR)?;
        let (grabs, _) = pick("grabs", DEFAULT_GRABS_SELECTOR)?;
        let (pubdate, _) = pick("pubdate", DEFAULT_PUBDATE_SELECTOR)?;
        let (promo, _) = pick("promo", DEFAULT_PROMO_SELECTOR)?;
        let (labels, _) = pick("labels", DEFAULT_LABELS_SELECTOR)?;
        let (imdb, _) = pick("imdb", DEFAULT_IMDB_SELECTOR)?;
        Ok(Self {
            row,
            title,
            description,
            enclosure,
            page_url,
            size,
            seeders,
            peers,
            grabs,
            pubdate,
            promo,
            labels,
            imdb,
            cells: compile_selector(DEFAULT_CELL_SELECTOR, "cells")?,
            anchors: compile_selector("a[href]", "anchors")?,
            any: compile_selector("*", "any")?,
            pagination: compile_selector(DEFAULT_PAGINATION_SELECTOR, "pagination")?,
            default_row,
            custom: CustomFields {
                enclosure: custom_enclosure,
                size: custom_size,
            },
        })
    }
}

fn element_text(element: ElementRef<'_>) -> String {
    let mut out = String::new();
    for text in element.text() {
        if out.len() >= MAX_ELEMENT_TEXT_BYTES {
            break;
        }
        let remaining = MAX_ELEMENT_TEXT_BYTES - out.len();
        if text.len() <= remaining {
            out.push_str(text);
        } else {
            let mut end = remaining;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&text[..end]);
            break;
        }
    }
    normalize_text(&out)
}

/// 把 `raw` 追加到 `target`，总长度硬限 `max_bytes` 字节（按字符边界安全截断）。
fn push_capped(target: &mut String, raw: &str, max_bytes: usize) {
    if target.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - target.len();
    if raw.len() <= remaining {
        target.push_str(raw);
        return;
    }
    let mut end = remaining;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&raw[..end]);
}

fn first_selector_text(row: ElementRef<'_>, selector: &Selector) -> String {
    for element in row.select(selector) {
        let text = element_text(element);
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

fn first_selector_text_or_title(row: ElementRef<'_>, selector: &Selector) -> Option<String> {
    for element in row.select(selector) {
        let text = element_text(element);
        let title = element
            .attr("title")
            .map(normalize_text)
            .filter(|title| !title.is_empty());
        if let Some(title) = title.as_deref() {
            if looks_like_date(title) {
                return Some(title.to_owned());
            }
        }
        if !text.is_empty() {
            return Some(text);
        }
        if let Some(title) = title {
            return Some(title);
        }
    }
    None
}

fn first_selector_u32(row: ElementRef<'_>, selector: &Selector) -> Option<u32> {
    for element in row.select(selector) {
        if let Some(value) = parse_u32_prefix(&element_text(element)) {
            return Some(value);
        }
    }
    None
}

fn looks_like_date(raw: &str) -> bool {
    raw.contains('-') && raw.chars().any(|character| character.is_ascii_digit())
}

fn is_download_href(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    lower.contains("download.php") || lower.contains("/download/")
}

fn find_enclosure(row: ElementRef<'_>, sel: &HtmlSelectors, base_url: &Url) -> Option<String> {
    let mut magnet: Option<String> = None;
    for element in row.select(&sel.enclosure) {
        let candidate = element.attr("href").map(str::to_owned).or_else(|| {
            let text = element_text(element);
            (!text.is_empty()).then_some(text)
        });
        let Some(raw) = candidate else {
            continue;
        };
        if let Some(found) = normalize_magnet(&raw) {
            if magnet.is_none() {
                magnet = Some(found);
            }
            continue;
        }
        if let Some(url) = resolve_http_link(base_url, &raw) {
            if sel.custom.enclosure || is_download_href(&raw) {
                return Some(url);
            }
        }
    }
    for anchor in row.select(&sel.anchors) {
        let Some(href) = anchor.attr("href") else {
            continue;
        };
        if let Some(found) = normalize_magnet(href) {
            if magnet.is_none() {
                magnet = Some(found);
            }
            continue;
        }
        if is_download_href(href) {
            if let Some(url) = resolve_http_link(base_url, href) {
                return Some(url);
            }
        }
    }
    magnet
}

fn text_has_hr_marker(lower: &str) -> bool {
    if lower.contains("hitandrun")
        || lower.contains("hit_and_run")
        || lower.contains("hit and run")
        || lower.contains("hit&run")
        || lower.contains("hit&amp;run")
    {
        return true;
    }
    lower
        .split(|character: char| !(character.is_ascii_alphanumeric() || character == '&'))
        .any(|token| token == "h&r")
}

fn row_has_hit_and_run(row: ElementRef<'_>, any: &Selector, row_text: &str) -> bool {
    if text_has_hr_marker(&row_text.to_ascii_lowercase()) {
        return true;
    }
    for element in row.select(any) {
        for attr in ["class", "title", "alt"] {
            if let Some(value) = element.attr(attr) {
                if text_has_hr_marker(&value.to_ascii_lowercase()) {
                    return true;
                }
            }
        }
    }
    false
}

fn parse_html_row(
    row: ElementRef<'_>,
    sel: &HtmlSelectors,
    base_url: &Url,
) -> Option<ParsedTorrent> {
    let row_text = element_text(row);
    let details = row.select(&sel.page_url).next();
    let mut title = first_selector_text(row, &sel.title);
    if title.is_empty() {
        if let Some(element) = row.select(&sel.title).next() {
            if let Some(value) = element.attr("title") {
                title = normalize_text(value);
            }
        }
    }
    if title.is_empty() {
        if let Some(element) = details {
            title = element_text(element);
        }
    }
    let page_url = details
        .and_then(|element| element.attr("href"))
        .and_then(|href| resolve_http_link(base_url, href));
    if title.is_empty() && page_url.is_none() {
        return None;
    }
    let mut torrent = ParsedTorrent {
        title: truncate_chars(&title, MAX_TITLE_CHARS),
        page_url,
        ..ParsedTorrent::default()
    };
    torrent.description = truncate_chars(
        &first_selector_text(row, &sel.description),
        MAX_DESCRIPTION_CHARS,
    );
    torrent.enclosure = find_enclosure(row, sel, base_url);

    let cells: Vec<ElementRef<'_>> = row.select(&sel.cells).collect();
    let mut size_cell_index: Option<usize> = None;
    let mut size: Option<u64> = None;
    for (index, cell) in cells.iter().enumerate() {
        if let Some(value) = parse_size_bytes(&element_text(*cell)) {
            if size_cell_index.is_none() {
                size_cell_index = Some(index);
            }
            if size.is_none() {
                size = Some(value);
            }
        }
    }
    if sel.custom.size {
        for element in row.select(&sel.size) {
            if let Some(value) = parse_size_bytes(&element_text(element)) {
                size = Some(value);
                break;
            }
            if let Some(value) = element.attr("title").and_then(parse_size_bytes) {
                size = Some(value);
                break;
            }
        }
    }
    if size.is_none() {
        size = parse_size_bytes(&row_text);
    }
    torrent.size = size.unwrap_or(0);

    let positional = |offset: usize| -> Option<u32> {
        let index = size_cell_index?.checked_add(offset)?;
        let cell = cells.get(index)?;
        parse_u32_prefix(&element_text(*cell))
    };
    torrent.seeders = first_selector_u32(row, &sel.seeders)
        .or_else(|| positional(1))
        .unwrap_or(0);
    torrent.peers = first_selector_u32(row, &sel.peers)
        .or_else(|| positional(2))
        .unwrap_or(0);
    torrent.grabs = first_selector_u32(row, &sel.grabs)
        .or_else(|| positional(3))
        .unwrap_or(0);

    let mut pubdate = first_selector_text_or_title(row, &sel.pubdate);
    if pubdate.is_none() {
        if let Some(index) = size_cell_index.and_then(|index| index.checked_add(4)) {
            if let Some(cell) = cells.get(index) {
                let text = element_text(*cell);
                let title_attr = cell
                    .attr("title")
                    .map(normalize_text)
                    .filter(|title| looks_like_date(title))
                    .or_else(|| {
                        cell.select(&sel.any)
                            .filter_map(|element| element.attr("title"))
                            .map(normalize_text)
                            .find(|title| looks_like_date(title))
                    });
                pubdate = title_attr.or_else(|| (!text.is_empty()).then_some(text));
            }
        }
    }
    torrent.pubdate = pubdate.map(|value| truncate_chars(&value, MAX_PUBDATE_CHARS));

    let mut imdb = None;
    for element in row.select(&sel.imdb) {
        if let Some(id) = extract_imdb(&element_text(element)) {
            imdb = Some(id);
            break;
        }
        if let Some(id) = element.attr("href").and_then(extract_imdb) {
            imdb = Some(id);
            break;
        }
    }
    if imdb.is_none() {
        imdb = extract_imdb(&row_text);
    }
    if imdb.is_none() {
        for element in row.select(&sel.anchors) {
            if let Some(id) = element.attr("href").and_then(extract_imdb) {
                imdb = Some(id);
                break;
            }
        }
    }
    torrent.imdbid = imdb;

    let mut labels: Vec<String> = Vec::new();
    for element in row.select(&sel.labels) {
        push_label(&mut labels, &element_text(element));
    }
    torrent.labels = labels;

    torrent.hit_and_run = row_has_hit_and_run(row, &sel.any, &row_text);

    let mut promo_raw = String::new();
    for element in row.select(&sel.promo) {
        for child in element.children() {
            if let Some(text) = child.value().as_text() {
                push_capped(&mut promo_raw, &text.text, MAX_PROMO_CHARS);
            }
            if promo_raw.len() >= MAX_PROMO_CHARS {
                break;
            }
        }
        if promo_raw.len() >= MAX_PROMO_CHARS {
            break;
        }
        for attr in ["title", "alt", "class"] {
            if let Some(value) = element.attr(attr) {
                push_capped(&mut promo_raw, value, MAX_PROMO_CHARS);
                push_capped(&mut promo_raw, " ", MAX_PROMO_CHARS);
            }
            if promo_raw.len() >= MAX_PROMO_CHARS {
                break;
            }
        }
        if promo_raw.len() >= MAX_PROMO_CHARS {
            break;
        }
    }
    if let Some(promo) = parse_promo(&promo_raw) {
        torrent.downloadvolumefactor = promo.download;
        torrent.uploadvolumefactor = promo.upload;
        torrent.volume_factor = promo.volume;
    }
    Some(torrent)
}

/// 有界 HTML5 树构建 sink 的轻量节点：只保留父子关系、元素名与高度上界，
/// 不保存属性/文本/DOM 节点内容；用于在 html5ever 完整树构建语义下提前拒绝
/// 超深或超大 HTML，避免近似标签栈被作用域/格式化元素重建等规则绕过。
const NO_NODE: usize = usize::MAX;

struct BoundedNode {
    name: Option<QualName>,
    parent: Option<usize>,
    first_child: usize,
    next_sibling: usize,
    template_contents: Option<usize>,
    is_element: bool,
    depth: usize,
}

/// 使用 html5ever 树构建器但不构建真实 DOM 的预扫描 sink。
struct BoundedTreeSink {
    nodes: Vec<BoundedNode>,
    error: Option<&'static str>,
    created_nodes: usize,
    fallback_name: QualName,
}

impl BoundedTreeSink {
    fn new() -> Self {
        Self {
            nodes: vec![BoundedNode {
                name: None,
                parent: None,
                first_child: NO_NODE,
                next_sibling: NO_NODE,
                template_contents: None,
                is_element: false,
                depth: 0,
            }],
            error: None,
            created_nodes: 0,
            fallback_name: QualName::new(None, Namespace::from(""), LocalName::from("")),
        }
    }

    fn allocate_node(&mut self, name: Option<QualName>, is_element: bool) -> usize {
        if self.error.is_some() {
            return 0;
        }
        // html5ever 的文档解析会隐式创建 html/head/body 三个元素；留出 3 个
        // 隐式节点余量，使显式 100000 个标签仍可通过、100001 个被拒绝。
        let limit = MAX_HTML_NODES.saturating_add(3);
        if self.created_nodes >= limit {
            self.error = Some("html page has too many tags");
            return 0;
        }
        self.created_nodes += 1;
        self.nodes.push(BoundedNode {
            name,
            parent: None,
            first_child: NO_NODE,
            next_sibling: NO_NODE,
            template_contents: None,
            is_element,
            depth: 0,
        });
        self.nodes.len().saturating_sub(1)
    }

    fn subtree_height(&self, handle: usize) -> usize {
        let Some(node) = self.nodes.get(handle) else {
            return 0;
        };
        let mut child = node.first_child;
        let mut child_max = 0_usize;
        while child != NO_NODE {
            let next = self
                .nodes
                .get(child)
                .map_or(NO_NODE, |node| node.next_sibling);
            child_max = child_max.max(self.subtree_height(child));
            child = next;
        }
        if node.is_element {
            child_max.saturating_add(1)
        } else {
            child_max
        }
    }

    fn node_depth(&self, handle: usize) -> usize {
        self.nodes.get(handle).map_or(0, |node| node.depth)
    }

    fn assign_depth(&mut self, handle: usize, depth: usize) {
        let Some(node) = self.nodes.get_mut(handle) else {
            return;
        };
        node.depth = depth;
        let mut child = node.first_child;
        while child != NO_NODE {
            let next = self
                .nodes
                .get(child)
                .map_or(NO_NODE, |node| node.next_sibling);
            let child_depth = depth.saturating_add(usize::from(
                self.nodes.get(child).is_some_and(|node| node.is_element),
            ));
            self.assign_depth(child, child_depth);
            child = next;
        }
    }

    fn link_child(&mut self, parent: usize, child: usize) {
        let old_first = self
            .nodes
            .get(parent)
            .map_or(NO_NODE, |node| node.first_child);
        if let Some(node) = self.nodes.get_mut(child) {
            node.parent = Some(parent);
            node.next_sibling = old_first;
        }
        if let Some(node) = self.nodes.get_mut(parent) {
            node.first_child = child;
        }
    }

    /// 计算把 `child` 挂到 `parent` 下的新深度，并在超限时记录错误。
    fn child_attach_depth(&mut self, parent: usize, child: usize) -> Option<usize> {
        let parent_depth = self.node_depth(parent);
        let child_is_element = self.nodes.get(child).is_some_and(|node| node.is_element);
        let child_depth = parent_depth.saturating_add(usize::from(child_is_element));
        let child_height = self.subtree_height(child);
        let max_depth = if child_is_element {
            child_depth.saturating_add(child_height.saturating_sub(1))
        } else {
            child_depth.saturating_add(child_height)
        };
        if max_depth > MAX_HTML_DEPTH {
            self.error = Some("html page is nested too deeply");
            return None;
        }
        Some(child_depth)
    }

    fn detach(&mut self, handle: usize) {
        let Some(old_parent) = self.nodes.get(handle).and_then(|node| node.parent) else {
            return;
        };
        let first = self
            .nodes
            .get(old_parent)
            .map_or(NO_NODE, |node| node.first_child);
        if first == handle {
            let next = self
                .nodes
                .get(handle)
                .map_or(NO_NODE, |node| node.next_sibling);
            if let Some(parent) = self.nodes.get_mut(old_parent) {
                parent.first_child = next;
            }
        } else {
            let mut previous = first;
            while previous != NO_NODE {
                let next = self
                    .nodes
                    .get(previous)
                    .map_or(NO_NODE, |node| node.next_sibling);
                if next == handle {
                    let after = self
                        .nodes
                        .get(handle)
                        .map_or(NO_NODE, |node| node.next_sibling);
                    if let Some(node) = self.nodes.get_mut(previous) {
                        node.next_sibling = after;
                    }
                    break;
                }
                previous = next;
            }
        }
        if let Some(node) = self.nodes.get_mut(handle) {
            node.parent = None;
            node.next_sibling = NO_NODE;
        }
    }

    fn attach(&mut self, parent: usize, child: usize) {
        if self.error.is_some()
            || parent == child
            || child == 0
            || self.nodes.get(parent).is_none()
            || self.nodes.get(child).is_none()
        {
            return;
        }
        let Some(child_depth) = self.child_attach_depth(parent, child) else {
            return;
        };
        self.detach(child);
        self.link_child(parent, child);
        self.assign_depth(child, child_depth);
    }

    fn append_before(&mut self, sibling: usize, child: usize) {
        if self.error.is_some() || child == 0 || child == sibling || self.nodes.get(child).is_none()
        {
            return;
        }
        let Some(parent) = self.nodes.get(sibling).and_then(|node| node.parent) else {
            return;
        };
        if parent == child {
            return;
        }
        let Some(child_depth) = self.child_attach_depth(parent, child) else {
            return;
        };
        self.detach(child);
        self.link_child(parent, child);
        self.assign_depth(child, child_depth);
    }
}

impl TreeSink for BoundedTreeSink {
    type Handle = usize;
    type Output = Result<(), &'static str>;

    fn finish(self) -> Self::Output {
        match self.error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn parse_error(&mut self, _msg: Cow<'static, str>) {}

    fn get_document(&mut self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> ExpandedName<'a> {
        self.nodes
            .get(*target)
            .and_then(|node| node.name.as_ref())
            .unwrap_or(&self.fallback_name)
            .expanded()
    }

    fn create_element(
        &mut self,
        name: QualName,
        _attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        self.allocate_node(Some(name), true)
    }

    fn create_comment(&mut self, _text: StrTendril) -> Self::Handle {
        self.allocate_node(None, false)
    }

    fn create_pi(&mut self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.allocate_node(None, false)
    }

    fn append(&mut self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        if let NodeOrText::AppendNode(child) = child {
            self.attach(*parent, child);
        }
    }

    fn append_based_on_parent_node(
        &mut self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        if self
            .nodes
            .get(*element)
            .is_some_and(|node| node.parent.is_some())
        {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &mut self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&mut self, target: &Self::Handle) -> Self::Handle {
        if self.error.is_some() {
            return 0;
        }
        if let Some(node) = self.nodes.get(*target) {
            if let Some(fragment) = node.template_contents {
                return fragment;
            }
        } else {
            return 0;
        }
        let fragment = self.allocate_node(None, false);
        if fragment == 0 {
            return 0;
        }
        if let Some(node) = self.nodes.get_mut(*target) {
            node.template_contents = Some(fragment);
        }
        // 与 scraper 的 DOM 一致：模板内容 fragment 是 template 元素的子节点，
        // 其内部元素深度从 template 继续累加，不能从根重新计数。
        self.attach(*target, fragment);
        fragment
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&mut self, _mode: QuirksMode) {}

    fn append_before_sibling(
        &mut self,
        sibling: &Self::Handle,
        new_node: NodeOrText<Self::Handle>,
    ) {
        if let NodeOrText::AppendNode(child) = new_node {
            self.append_before(*sibling, child);
        }
    }

    fn add_attrs_if_missing(&mut self, _target: &Self::Handle, _attrs: Vec<Attribute>) {}

    fn remove_from_parent(&mut self, target: &Self::Handle) {
        if self.error.is_none() {
            self.detach(*target);
        }
    }

    fn reparent_children(&mut self, node: &Self::Handle, new_parent: &Self::Handle) {
        if self.error.is_some()
            || node == new_parent
            || self.nodes.get(*node).is_none()
            || self.nodes.get(*new_parent).is_none()
        {
            return;
        }
        let first_child = match self.nodes.get_mut(*node) {
            Some(node) => {
                let first = node.first_child;
                node.first_child = NO_NODE;
                first
            }
            None => return,
        };
        let mut child = first_child;
        while child != NO_NODE {
            let next = self
                .nodes
                .get(child)
                .map_or(NO_NODE, |node| node.next_sibling);
            if let Some(node) = self.nodes.get_mut(child) {
                node.next_sibling = NO_NODE;
            }
            let Some(child_depth) = self.child_attach_depth(*new_parent, child) else {
                return;
            };
            self.link_child(*new_parent, child);
            self.assign_depth(child, child_depth);
            child = next;
        }
    }
}

/// 用 html5ever 的有界树构建 sink 预扫描 HTML。
///
/// 与 `Html::parse_document` 使用同一 HTML5 树构建语义（void 元素、原始文本、
/// 注释/CDATA、作用域、adoption agency、隐式元素与重挂载均按规范处理），但
/// 不保存属性/文本/DOM 节点内容；仅跟踪父子关系与高度上界，节点数超过
/// [`MAX_HTML_NODES`] 或元素嵌套深度超过 [`MAX_HTML_DEPTH`] 时返回
/// [`ClientError::InvalidResponse`]，不会构建超深 DOM 造成 CPU/内存 DoS。
fn prescan_html(html: &str) -> Result<(), ClientError> {
    prescan_html_attributes(html)?;
    let sink = BoundedTreeSink::new();
    parse_document(sink, ParseOpts::default())
        .one(html)
        .map_err(|message| ClientError::InvalidResponse(message.to_owned()))
}

/// HTML5 raw-text / RCDATA 元素：进入后忽略内部伪标签、引号与注释起始，
/// 直到匹配到对应结束标签（ASCII 大小写不敏感，后接空白、`>` 或 `/`）。
const HTML_RAW_TEXT_TAGS: [&[u8]; 9] = [
    b"script",
    b"style",
    b"textarea",
    b"title",
    b"xmp",
    b"iframe",
    b"noembed",
    b"noframes",
    b"noscript",
];

/// 在调用 html5ever 之前做线性、引号感知的原始字节属性预扫描。
///
/// 只统计真实标签内的属性数量：单标签超过 64 或整页超过 100,000 立即拒绝，
/// 避免海量属性在树构建阶段产生超线性开销。状态机同时识别 HTML5 注释的
/// `<!-->` / `<!--->` / `-->` / `--!>` 关闭形态，并跳过 raw-text / RCDATA
/// 元素（script/style/textarea/title/xmp/iframe/noembed/noframes/noscript）
/// 的内容，防止把脚本或样式里的伪标签误计为属性。
fn prescan_html_attributes(html: &str) -> Result<(), ClientError> {
    let bytes = html.as_bytes();
    let mut index = 0_usize;
    let mut total_attributes = 0_usize;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }
        if bytes[index..].starts_with(b"<!--") {
            let Some(end) = find_html_comment_end(bytes, index + 4) else {
                break;
            };
            index = end;
            continue;
        }
        if index + 1 >= bytes.len() {
            break;
        }
        let next = bytes[index + 1];
        if next == b'!' || next == b'?' || next == b'/' {
            index += 2;
            while index < bytes.len() && bytes[index] != b'>' {
                index += 1;
            }
            if index < bytes.len() {
                index += 1;
            }
            continue;
        }
        if !next.is_ascii_alphabetic() {
            index += 1;
            continue;
        }
        let name_start = index + 1;
        let mut name_end = name_start;
        while name_end < bytes.len()
            && !bytes[name_end].is_ascii_whitespace()
            && !matches!(bytes[name_end], b'>' | b'/')
        {
            name_end += 1;
        }
        let tag_name = &bytes[name_start..name_end];
        index = name_end;
        let mut tag_attributes = 0_usize;
        loop {
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index >= bytes.len() {
                break;
            }
            match bytes[index] {
                b'>' => {
                    index += 1;
                    break;
                }
                b'/' => {
                    index += 1;
                    continue;
                }
                _ => {}
            }
            let attribute_start = index;
            while index < bytes.len()
                && !bytes[index].is_ascii_whitespace()
                && !matches!(bytes[index], b'=' | b'>' | b'/')
            {
                index += 1;
            }
            if index == attribute_start {
                index += 1;
                continue;
            }
            tag_attributes += 1;
            total_attributes += 1;
            if tag_attributes > MAX_HTML_ATTRIBUTES_PER_TAG {
                return Err(ClientError::InvalidResponse(format!(
                    "html tag exceeds {MAX_HTML_ATTRIBUTES_PER_TAG} attributes"
                )));
            }
            if total_attributes > MAX_HTML_ATTRIBUTES_TOTAL {
                return Err(ClientError::InvalidResponse(format!(
                    "html page exceeds {MAX_HTML_ATTRIBUTES_TOTAL} attributes"
                )));
            }
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < bytes.len() && bytes[index] == b'=' {
                index += 1;
                while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
                    let quote = bytes[index];
                    index += 1;
                    while index < bytes.len() && bytes[index] != quote {
                        index += 1;
                    }
                    if index < bytes.len() {
                        index += 1;
                    }
                } else {
                    while index < bytes.len()
                        && !bytes[index].is_ascii_whitespace()
                        && bytes[index] != b'>'
                    {
                        index += 1;
                    }
                }
            }
        }
        if HTML_RAW_TEXT_TAGS
            .iter()
            .any(|candidate| tag_name.eq_ignore_ascii_case(candidate))
        {
            let Some(end) = find_html_raw_text_end(bytes, index, tag_name) else {
                break;
            };
            index = end;
        }
    }
    Ok(())
}

/// 查找 HTML5 注释结束位置（返回结束后的下标）。
fn find_html_comment_end(bytes: &[u8], start: usize) -> Option<usize> {
    if start < bytes.len() && bytes[start] == b'>' {
        return Some(start + 1);
    }
    if start + 1 < bytes.len() && bytes[start] == b'-' && bytes[start + 1] == b'>' {
        return Some(start + 2);
    }
    let mut index = start;
    while index + 2 < bytes.len() {
        if bytes[index] == b'-' && bytes[index + 1] == b'-' {
            if bytes[index + 2] == b'>' {
                return Some(index + 3);
            }
            if bytes[index + 2] == b'!' && index + 3 < bytes.len() && bytes[index + 3] == b'>' {
                return Some(index + 4);
            }
        }
        index += 1;
    }
    None
}

/// 查找 raw-text / RCDATA 元素对应的结束标签（返回结束标签后的下标）。
fn find_html_raw_text_end(bytes: &[u8], mut index: usize, tag_name: &[u8]) -> Option<usize> {
    while index + 2 + tag_name.len() <= bytes.len() {
        if bytes[index] == b'<'
            && bytes[index + 1] == b'/'
            && bytes[index + 2..index + 2 + tag_name.len()].eq_ignore_ascii_case(tag_name)
        {
            let after = index + 2 + tag_name.len();
            if after >= bytes.len()
                || bytes[after].is_ascii_whitespace()
                || matches!(bytes[after], b'>' | b'/')
            {
                let mut end = after;
                while end < bytes.len() && bytes[end] != b'>' {
                    end += 1;
                }
                return Some(if end < bytes.len() { end + 1 } else { end });
            }
        }
        index += 1;
    }
    None
}

/// 解析 NexusPHP 风格 `torrents.php` 页面（`table.torrents` 行）。
///
/// `note` 可提供 `selectors` 对象覆盖默认 CSS 选择器（`row`、`title`、
/// `description`、`enclosure`、`page_url`、`size`、`seeders`、`peers`、
/// `grabs`、`pubdate`、`promo`、`labels`、`imdb`）。所有链接都经过
/// [`resolve_site_url`] 的同主机校验；`enclosure` 另外接受合法的
/// `magnet:?xt=urn:btih:...`。最多返回 [`MAX_TORRENTS_PER_SITE_PAGE`] 条，
/// 超出的条目被丢弃并置 `truncated`。非法 CSS 选择器返回
/// [`ClientError::InvalidResponse`]，畸形 HTML 不会 panic。
pub fn parse_nexusphp_html(
    html: &str,
    base_url: &Url,
    note: Option<&Value>,
) -> Result<ParsedSitePage, ClientError> {
    let selectors = HtmlSelectors::from_note(note)?;
    prescan_html(html)?;
    if selectors.default_row {
        let rows = extract_default_torrent_rows(html);
        if !rows.is_empty() {
            let mut page = ParsedSitePage::default();
            for row_html in rows {
                if page.items.len() >= MAX_TORRENTS_PER_SITE_PAGE {
                    page.truncated = true;
                    break;
                }
                let wrapped =
                    format!("<table class=\"torrents\"><tbody>{row_html}</tbody></table>");
                let document = Html::parse_fragment(&wrapped);
                let Some(row) = document.select(&selectors.row).next() else {
                    continue;
                };
                let is_header = row.value().attr("class").is_some_and(|class| {
                    class
                        .split_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("colhead"))
                });
                if is_header {
                    continue;
                }
                let Some(torrent) = parse_html_row(row, &selectors, base_url) else {
                    continue;
                };
                page.items.push(torrent);
            }
            page.can_continue = page.truncated || raw_has_page_href(html);
            return Ok(page);
        }
    }
    let document = Html::parse_document(html);
    let mut page = ParsedSitePage::default();
    for row in document.select(&selectors.row) {
        let is_header = row.value().attr("class").is_some_and(|class| {
            class
                .split_whitespace()
                .any(|token| token.eq_ignore_ascii_case("colhead"))
        });
        if is_header {
            continue;
        }
        if page.items.len() >= MAX_TORRENTS_PER_SITE_PAGE {
            page.truncated = true;
            break;
        }
        let Some(torrent) = parse_html_row(row, &selectors, base_url) else {
            continue;
        };
        page.items.push(torrent);
    }
    page.can_continue = page.truncated || document.select(&selectors.pagination).next().is_some();
    Ok(page)
}

/// 默认 NexusPHP 表格的行级提取：只扫描标签边界，按顶层 `table.torrents` 的
/// 直接行切片，随后逐行构造小 DOM，避免 500 行大表一次性常驻完整 DOM。
fn extract_default_torrent_rows(html: &str) -> Vec<&str> {
    let bytes = html.as_bytes();
    let mut rows: Vec<&str> = Vec::new();
    let mut cursor = 0usize;
    let mut table_depth = 0usize;
    let mut torrent_depth: Option<usize> = None;
    let mut row_start: Option<(usize, usize)> = None;
    while cursor < bytes.len() {
        let Some(relative) = bytes[cursor..].iter().position(|byte| *byte == b'<') else {
            break;
        };
        let tag_start = cursor + relative;
        if html[tag_start..].starts_with("<!--") {
            if let Some(end) = html[tag_start + 4..].find("-->") {
                cursor = tag_start + 4 + end + 3;
                continue;
            }
            break;
        }
        let mut index = tag_start + 1;
        let closing = bytes.get(index) == Some(&b'/');
        if closing {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'-' | b':' | b'_'))
        {
            index += 1;
        }
        let name = &html[name_start..index];
        if name.is_empty() {
            cursor = tag_start + 1;
            continue;
        }
        let mut quote: Option<u8> = None;
        while index < bytes.len() {
            let byte = bytes[index];
            if let Some(active) = quote {
                if byte == active {
                    quote = None;
                }
            } else if byte == b'"' || byte == b'\'' {
                quote = Some(byte);
            } else if byte == b'>' {
                break;
            }
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let tag_end = index + 1;
        let tag = &html[tag_start..tag_end];
        let self_closing = tag.trim_end_matches('>').trim_end().ends_with('/');
        if name.eq_ignore_ascii_case("table") {
            if closing {
                table_depth = table_depth.saturating_sub(1);
                if torrent_depth.is_some_and(|depth| table_depth < depth) {
                    torrent_depth = None;
                }
            } else if !self_closing {
                table_depth += 1;
                if torrent_depth.is_none() && tag_has_class_token(tag, "torrents") {
                    torrent_depth = Some(table_depth);
                }
            }
        } else if name.eq_ignore_ascii_case("tr") {
            if let Some(target_depth) = torrent_depth {
                if closing {
                    if let Some((start, start_depth)) = row_start {
                        if table_depth == start_depth {
                            rows.push(&html[start..tag_start]);
                            row_start = None;
                        }
                    }
                } else if !self_closing && table_depth == target_depth && row_start.is_none() {
                    row_start = Some((tag_start, table_depth));
                }
            }
        }
        cursor = tag_end;
    }
    rows
}

/// 在标签字符串中查找属性值是否包含指定 class token（大小写不敏感）。
fn tag_has_class_token(tag: &str, token: &str) -> bool {
    let Some(value) = tag_attribute_value(tag, "class") else {
        return false;
    };
    value
        .split_whitespace()
        .any(|candidate| candidate.eq_ignore_ascii_case(token))
}

/// 提取标签中指定属性的值（简单扫描，支持单双引号与无引号属性）。
fn tag_attribute_value<'a>(tag: &'a str, attribute: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || matches!(bytes[index], b'<' | b'/' | b'>') {
            index += 1;
            continue;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'/' | b'>')
        {
            index += 1;
        }
        let name = &tag[name_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let value = match bytes.get(index) {
            Some(b'"') | Some(b'\'') => {
                let quote = bytes[index];
                index += 1;
                let value_start = index;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
                let value = &tag[value_start..index];
                if index < bytes.len() {
                    index += 1;
                }
                value
            }
            _ => {
                let value_start = index;
                while index < bytes.len()
                    && !bytes[index].is_ascii_whitespace()
                    && bytes[index] != b'>'
                {
                    index += 1;
                }
                &tag[value_start..index]
            }
        };
        if name.eq_ignore_ascii_case(attribute) {
            return Some(value);
        }
    }
    None
}

/// 原始 HTML 中是否存在带 `page=` 的 href（默认分页选择器的轻量等价判断）。
///
/// 单遍 O(n) 扫描：按标签与属性值边界推进游标，解析完一个属性值后直接跳到值结束
/// 位置，既避免恶意重复 `href=` 导致的 O(n²) 回退，也不会把其它属性值内部的
/// `href=` 文本误判为真实属性。
fn raw_has_page_href(html: &str) -> bool {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut cursor = 0_usize;
    while cursor < len {
        if bytes[cursor] != b'<' {
            cursor += 1;
            continue;
        }
        let mut index = cursor + 1;
        while index < len
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'>' | b'/')
        {
            index += 1;
        }
        while index < len {
            while index < len && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index >= len || bytes[index] == b'>' {
                break;
            }
            if bytes[index] == b'/' {
                index += 1;
                continue;
            }
            let name_start = index;
            while index < len
                && !bytes[index].is_ascii_whitespace()
                && !matches!(bytes[index], b'=' | b'>' | b'/')
            {
                index += 1;
            }
            let name_end = index;
            while index < len && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if bytes.get(index) != Some(&b'=') {
                if name_end == name_start {
                    index += 1;
                }
                continue;
            }
            index += 1;
            while index < len && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            let (value_start, value_end, after) = match bytes.get(index).copied() {
                Some(quote @ (b'"' | b'\'')) => {
                    let start = index + 1;
                    let mut end = start;
                    while end < len && bytes[end] != quote {
                        end += 1;
                    }
                    let after = if end < len { end + 1 } else { end };
                    (start, end, after)
                }
                _ => {
                    let start = index;
                    let mut end = start;
                    while end < len && !bytes[end].is_ascii_whitespace() && bytes[end] != b'>' {
                        end += 1;
                    }
                    (start, end, end)
                }
            };
            if name_end - name_start == 4
                && bytes[name_start..name_end].eq_ignore_ascii_case(b"href")
                && bytes[value_start..value_end]
                    .windows(5)
                    .any(|window| window.eq_ignore_ascii_case(b"page="))
            {
                return true;
            }
            index = after;
        }
        cursor = index.saturating_add(1);
    }
    false
}

// ---------------------------------------------------------------------------
// RSS 2.0 / Atom / Torznab
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedField {
    Title,
    Description,
    Link,
    Pubdate,
    Category,
    Guid,
    Size,
    Seeders,
    Peers,
    Grabs,
    Imdb,
    Magnet,
    HitAndRun,
    DownloadFactor,
    UploadFactor,
    VolumeFactor,
}

struct FeedCapture {
    field: FeedField,
    depth: usize,
    text: String,
    text_len: usize,
}

impl FeedCapture {
    fn new(field: FeedField, depth: usize) -> Self {
        Self {
            field,
            depth,
            text: String::new(),
            text_len: 0,
        }
    }
}

#[derive(Default)]
struct FeedItem {
    title: String,
    description: String,
    link: Option<String>,
    enclosure: Option<String>,
    magnet: Option<String>,
    enclosure_length: Option<u64>,
    pubdate: Option<String>,
    labels: Vec<String>,
    size: Option<u64>,
    seeders: Option<u32>,
    peers: Option<u32>,
    grabs: Option<u32>,
    uploadvolumefactor: Option<f64>,
    downloadvolumefactor: Option<f64>,
    volume_factor: Option<String>,
    imdbid: Option<String>,
    hit_and_run: bool,
}

fn feed_local_name(raw: &[u8]) -> String {
    let local = raw.rsplit(|byte| *byte == b':').next().unwrap_or(raw);
    String::from_utf8_lossy(local).to_ascii_lowercase()
}

fn feed_field(name: &str) -> Option<FeedField> {
    match name {
        "title" => Some(FeedField::Title),
        "description" | "summary" | "content" | "encoded" => Some(FeedField::Description),
        "pubdate" | "published" | "updated" | "date" | "issued" => Some(FeedField::Pubdate),
        "guid" => Some(FeedField::Guid),
        "size" => Some(FeedField::Size),
        "seeders" => Some(FeedField::Seeders),
        "peers" | "leechers" => Some(FeedField::Peers),
        "grabs" | "completed" => Some(FeedField::Grabs),
        "imdb" | "imdbid" | "imdb_id" => Some(FeedField::Imdb),
        "magneturl" | "magnet_url" | "magnet" => Some(FeedField::Magnet),
        "hitandrun" | "hit_and_run" | "hit_and_run_required" => Some(FeedField::HitAndRun),
        "downloadvolumefactor" | "download_volume_factor" => Some(FeedField::DownloadFactor),
        "uploadvolumefactor" | "upload_volume_factor" => Some(FeedField::UploadFactor),
        "volume_factor" | "volumefactor" => Some(FeedField::VolumeFactor),
        _ => None,
    }
}

fn feed_attributes(e: &BytesStart<'_>) -> Result<Vec<(String, String)>, ClientError> {
    let mut out = Vec::new();
    for attr in e.attributes().with_checks(false) {
        if out.len() >= MAX_FEED_ATTRIBUTES {
            return Err(ClientError::InvalidResponse(
                "feed element has too many attributes".to_owned(),
            ));
        }
        let attr = attr.map_err(|error| {
            ClientError::InvalidResponse(format!("invalid feed attribute: {error}"))
        })?;
        let key = feed_local_name(attr.key.as_ref());
        let value = attr.unescape_value().map_err(|error| {
            ClientError::InvalidResponse(format!("invalid feed attribute value: {error}"))
        })?;
        out.push((key, value.into_owned()));
    }
    Ok(out)
}

fn feed_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn apply_link_attrs(href: &str, rel: Option<&str>, length: Option<&str>, item: &mut FeedItem) {
    let rel = rel.unwrap_or_default().trim().to_ascii_lowercase();
    if rel == "enclosure" {
        let href = href.trim();
        if !href.is_empty() && item.enclosure.is_none() {
            item.enclosure = Some(href.to_owned());
        }
        if let Some(length) = length.and_then(parse_size_value) {
            if length > 0 {
                item.enclosure_length = Some(length);
            }
        }
    } else if rel.is_empty() || rel == "alternate" || rel == "related" {
        let href = href.trim();
        if !href.is_empty() && item.link.is_none() {
            item.link = Some(href.to_owned());
        }
    }
}

fn apply_enclosure_attrs(attrs: &[(String, String)], item: &mut FeedItem) {
    if let Some(url) = feed_attr(attrs, "url").or_else(|| feed_attr(attrs, "href")) {
        let url = url.trim();
        if !url.is_empty() && item.enclosure.is_none() {
            item.enclosure = Some(url.to_owned());
        }
    }
    if let Some(length) = feed_attr(attrs, "length").and_then(parse_size_value) {
        if length > 0 {
            item.enclosure_length = Some(length);
        }
    }
}

fn apply_torznab_attr(item: &mut FeedItem, name: &str, value: &str) {
    let name = name.trim().to_ascii_lowercase();
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    match name.as_str() {
        "seeders" => {
            if item.seeders.is_none() {
                item.seeders = parse_u32_prefix(value);
            }
        }
        "peers" | "leechers" => {
            if item.peers.is_none() {
                item.peers = parse_u32_prefix(value);
            }
        }
        "grabs" | "completed" => {
            if item.grabs.is_none() {
                item.grabs = parse_u32_prefix(value);
            }
        }
        "size" => {
            if item.size.is_none() {
                item.size = parse_size_value(value);
            }
        }
        "downloadvolumefactor" | "download_volume_factor" => {
            if item.downloadvolumefactor.is_none() {
                item.downloadvolumefactor = parse_factor_text(value, true);
            }
        }
        "uploadvolumefactor" | "upload_volume_factor" => {
            if item.uploadvolumefactor.is_none() {
                item.uploadvolumefactor = parse_factor_text(value, false);
            }
        }
        "volume_factor" | "volumefactor" => {
            if item.volume_factor.is_none() {
                item.volume_factor = Some(truncate_chars(&normalize_text(value), MAX_PROMO_CHARS));
            }
        }
        "imdb" | "imdbid" | "imdb_id" => {
            if item.imdbid.is_none() {
                item.imdbid = normalize_imdb(value);
            }
        }
        "magneturl" | "magnet_url" | "magnet" => {
            if item.magnet.is_none() {
                item.magnet = normalize_magnet(value);
            }
        }
        "hitandrun" | "hit_and_run" | "hit_and_run_required" => {
            if parse_bool(value) == Some(true) {
                item.hit_and_run = true;
            }
        }
        "freeleech" => {
            if item.downloadvolumefactor.is_none() {
                if let Some((download, upload)) = string_flag_factors(value, true) {
                    item.downloadvolumefactor = download;
                    if item.uploadvolumefactor.is_none() {
                        item.uploadvolumefactor = upload;
                    }
                }
            }
        }
        "doubleup" | "double_up" => {
            if item.uploadvolumefactor.is_none() {
                if let Some((download, upload)) = string_flag_factors(value, false) {
                    item.uploadvolumefactor = upload;
                    if item.downloadvolumefactor.is_none() {
                        item.downloadvolumefactor = download;
                    }
                }
            }
        }
        "category" => push_label(&mut item.labels, value),
        _ => {}
    }
}

fn handle_feed_attrs(
    name: &str,
    attrs: &[(String, String)],
    item: &mut FeedItem,
) -> Option<FeedField> {
    match name {
        "attr" => {
            apply_torznab_attr(
                item,
                feed_attr(attrs, "name").unwrap_or_default(),
                feed_attr(attrs, "value").unwrap_or_default(),
            );
            None
        }
        "link" => {
            if let Some(href) = feed_attr(attrs, "href") {
                apply_link_attrs(
                    href,
                    feed_attr(attrs, "rel"),
                    feed_attr(attrs, "length"),
                    item,
                );
                None
            } else {
                Some(FeedField::Link)
            }
        }
        "enclosure" => {
            apply_enclosure_attrs(attrs, item);
            None
        }
        "category" => {
            if let Some(term) = feed_attr(attrs, "term") {
                push_label(&mut item.labels, term);
            }
            Some(FeedField::Category)
        }
        other => feed_field(other),
    }
}

fn apply_feed_capture(item: &mut FeedItem, capture: FeedCapture) {
    match capture.field {
        FeedField::Title => {
            if item.title.is_empty() {
                item.title = capture.text;
            }
        }
        FeedField::Description => {
            if item.description.is_empty() {
                item.description = capture.text;
            }
        }
        FeedField::Link | FeedField::Guid => {
            if item.link.is_none() {
                let text = normalize_text(&capture.text);
                if !text.is_empty() {
                    item.link = Some(text);
                }
            }
        }
        FeedField::Pubdate => {
            if item.pubdate.is_none() {
                let text = normalize_text(&capture.text);
                if !text.is_empty() {
                    item.pubdate = Some(text);
                }
            }
        }
        FeedField::Category => push_label(&mut item.labels, &capture.text),
        FeedField::Size => {
            if item.size.is_none() {
                item.size = parse_size_value(&capture.text);
            }
        }
        FeedField::Seeders => {
            if item.seeders.is_none() {
                item.seeders = parse_u32_prefix(&capture.text);
            }
        }
        FeedField::Peers => {
            if item.peers.is_none() {
                item.peers = parse_u32_prefix(&capture.text);
            }
        }
        FeedField::Grabs => {
            if item.grabs.is_none() {
                item.grabs = parse_u32_prefix(&capture.text);
            }
        }
        FeedField::Imdb => {
            if item.imdbid.is_none() {
                item.imdbid = normalize_imdb(&capture.text);
            }
        }
        FeedField::Magnet => {
            if item.magnet.is_none() {
                item.magnet = normalize_magnet(&capture.text);
            }
        }
        FeedField::HitAndRun => {
            if parse_bool(&capture.text) == Some(true) {
                item.hit_and_run = true;
            }
        }
        FeedField::DownloadFactor => {
            if item.downloadvolumefactor.is_none() {
                item.downloadvolumefactor = parse_factor_text(&capture.text, true);
            }
        }
        FeedField::UploadFactor => {
            if item.uploadvolumefactor.is_none() {
                item.uploadvolumefactor = parse_factor_text(&capture.text, false);
            }
        }
        FeedField::VolumeFactor => {
            if item.volume_factor.is_none() {
                let text = normalize_text(&capture.text);
                if !text.is_empty() {
                    item.volume_factor = Some(truncate_chars(&text, MAX_PROMO_CHARS));
                }
            }
        }
    }
}

fn push_capture_text(captures: &mut [FeedCapture], text: &str) {
    let Some(capture) = captures.last_mut() else {
        return;
    };
    if capture.text_len >= MAX_CAPTURE_CHARS {
        return;
    }
    let remaining = MAX_CAPTURE_CHARS - capture.text_len;
    let mut taken = 0_usize;
    for character in text.chars().take(remaining) {
        capture.text.push(character);
        taken += 1;
    }
    capture.text_len += taken;
}

fn finish_feed_item(item: FeedItem, base_url: &Url) -> Option<ParsedTorrent> {
    let raw_description = item.description;
    let description = truncate_chars(&html_to_text(&raw_description), MAX_DESCRIPTION_CHARS);
    let mut title = truncate_chars(&normalize_text(&item.title), MAX_TITLE_CHARS);
    if title.is_empty() {
        title = truncate_chars(&description, 120);
    }
    let enclosure = item
        .enclosure
        .as_deref()
        .and_then(|raw| accept_enclosure(base_url, raw))
        .or_else(|| item.magnet.as_deref().and_then(normalize_magnet))
        .or_else(|| item.enclosure.as_deref().and_then(normalize_magnet));
    let page_url = item
        .link
        .as_deref()
        .and_then(|raw| resolve_http_link(base_url, raw));
    if title.is_empty() && enclosure.is_none() && page_url.is_none() {
        return None;
    }
    let mut download = item.downloadvolumefactor;
    let mut upload = item.uploadvolumefactor;
    if download.is_none() && upload.is_none() {
        if let Some(promo) = promo_from_description(&raw_description, &description) {
            download = promo.download;
            upload = promo.upload;
        }
    }
    let mut volume_factor = item.volume_factor;
    finalize_factors(&mut download, &mut upload, &mut volume_factor);
    let size = item
        .size
        .or_else(|| item.enclosure_length.filter(|length| *length > 0))
        .or_else(|| parse_size_bytes(&description));
    let mut labels = item.labels;
    labels.truncate(MAX_LABELS);
    let imdbid = item
        .imdbid
        .or_else(|| extract_imdb(&raw_description))
        .or_else(|| extract_imdb(&description));
    Some(ParsedTorrent {
        title,
        description,
        enclosure,
        page_url,
        size: size.unwrap_or(0),
        seeders: item.seeders.unwrap_or(0),
        peers: item.peers.unwrap_or(0),
        grabs: item.grabs.unwrap_or(0),
        pubdate: item
            .pubdate
            .map(|value| truncate_chars(&normalize_text(&value), MAX_PUBDATE_CHARS)),
        uploadvolumefactor: upload,
        downloadvolumefactor: download,
        hit_and_run: item.hit_and_run,
        imdbid,
        labels,
        volume_factor,
    })
}

/// 解析 RSS 2.0 / Atom / Torznab XML 为种子列表。
///
/// 使用 `quick-xml` 事件流逐项解析（不构建 DOM），在遇到第 501 个
/// `<item>`/`<entry>` 时停止并置 `truncated`。支持 `<torznab:attr>` 的
/// `seeders`/`peers`/`leechers`/`size`/`downloadvolumefactor`/
/// `uploadvolumefactor`/`imdb`/`grabs`/`magneturl` 等属性，以及
/// `enclosure` 的 `url`/`length`、`link` 的文本或 `href`、`category` 的
/// 文本或 `term`。畸形 XML 返回 [`ClientError::InvalidResponse`]；根元素
/// 不是 RSS/Atom 的 XML 同样视为非法响应。
pub fn parse_feed_xml(xml: &[u8], base_url: &Url) -> Result<ParsedSitePage, ClientError> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<String> = Vec::new();
    let mut captures: Vec<FeedCapture> = Vec::new();
    let mut in_item = false;
    let mut item_depth = 0_usize;
    let mut item_captures = 0_usize;
    let mut item = FeedItem::default();
    let mut page = ParsedSitePage::default();
    let mut root: Option<String> = None;

    loop {
        let event = reader
            .read_event()
            .map_err(|error| ClientError::InvalidResponse(format!("invalid feed xml: {error}")))?;
        match event {
            Event::Start(ref e) => {
                let name = feed_local_name(e.name().as_ref());
                if root.is_none() {
                    root = Some(name.clone());
                }
                stack.push(name.clone());
                if stack.len() > MAX_FEED_DEPTH {
                    return Err(ClientError::InvalidResponse(
                        "feed xml is nested too deeply".to_owned(),
                    ));
                }
                let depth = stack.len();
                if !in_item && (name == "item" || name == "entry") {
                    if page.items.len() >= MAX_TORRENTS_PER_SITE_PAGE {
                        page.truncated = true;
                        break;
                    }
                    in_item = true;
                    item_depth = depth;
                    item_captures = 0;
                    item = FeedItem::default();
                    captures.clear();
                } else if in_item {
                    let attrs = feed_attributes(e)?;
                    if let Some(field) = handle_feed_attrs(&name, &attrs, &mut item) {
                        if captures.len() >= MAX_FEED_CAPTURES || item_captures >= MAX_FEED_CAPTURES
                        {
                            return Err(ClientError::InvalidResponse(
                                "feed item has too many fields".to_owned(),
                            ));
                        }
                        item_captures += 1;
                        captures.push(FeedCapture::new(field, depth));
                    }
                }
            }
            Event::Empty(ref e) => {
                let name = feed_local_name(e.name().as_ref());
                if root.is_none() {
                    root = Some(name.clone());
                }
                if in_item {
                    let attrs = feed_attributes(e)?;
                    let _ = handle_feed_attrs(&name, &attrs, &mut item);
                }
            }
            Event::Text(ref e) => {
                if in_item && !captures.is_empty() {
                    let text = e.unescape().map_err(|error| {
                        ClientError::InvalidResponse(format!("invalid feed text: {error}"))
                    })?;
                    push_capture_text(&mut captures, &text);
                }
            }
            Event::CData(ref e) => {
                if in_item && !captures.is_empty() {
                    let text = e.decode().map_err(|error| {
                        ClientError::InvalidResponse(format!("invalid feed cdata: {error}"))
                    })?;
                    push_capture_text(&mut captures, &text);
                }
            }
            Event::End(ref e) => {
                let name = feed_local_name(e.name().as_ref());
                let depth = stack.len();
                while captures
                    .last()
                    .is_some_and(|capture| capture.depth == depth)
                {
                    let Some(capture) = captures.pop() else {
                        break;
                    };
                    if in_item {
                        apply_feed_capture(&mut item, capture);
                    }
                }
                if in_item && depth == item_depth && (name == "item" || name == "entry") {
                    if let Some(torrent) = finish_feed_item(item, base_url) {
                        if page.items.len() >= MAX_TORRENTS_PER_SITE_PAGE {
                            page.truncated = true;
                            break;
                        }
                        page.items.push(torrent);
                    }
                    in_item = false;
                    item = FeedItem::default();
                }
                stack.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let Some(root) = root else {
        return Err(ClientError::InvalidResponse(
            "feed xml has no root element".to_owned(),
        ));
    };
    if !matches!(root.as_str(), "rss" | "feed" | "rdf" | "RDF") {
        return Err(ClientError::InvalidResponse(
            "xml document is not an RSS/Atom feed".to_owned(),
        ));
    }
    page.can_continue = page.truncated;
    Ok(page)
}

// ---------------------------------------------------------------------------
// JSON APIs
// ---------------------------------------------------------------------------

const AUTO_TITLE_PATHS: &[&str] = &[
    "attributes.name",
    "name",
    "title",
    "attributes.title",
    "groupName",
    "group_name",
];
const AUTO_DESCRIPTION_PATHS: &[&str] = &[
    "attributes.description",
    "description",
    "attributes.desc",
    "desc",
    "subtitle",
    "summary",
];
const AUTO_ENCLOSURE_PATHS: &[&str] = &[
    "attributes.download_link",
    "attributes.links.download_link",
    "links.download_link",
    "download_link",
    "attributes.download_url",
    "download_url",
    "download",
    "attributes.enclosure",
    "enclosure",
    "attributes.magnet_link",
    "magnet_link",
    "attributes.magneturl",
    "magneturl",
    "magnet",
];
const AUTO_PAGE_URL_PATHS: &[&str] = &[
    "attributes.details_link",
    "attributes.links.details_link",
    "links.details_link",
    "details_link",
    "attributes.page_url",
    "page_url",
    "attributes.details_url",
    "details_url",
    "details",
    "attributes.url",
    "url",
    "link",
];
const AUTO_SIZE_PATHS: &[&str] = &[
    "attributes.size",
    "size",
    "attributes.size_bytes",
    "size_bytes",
];
const AUTO_SEEDERS_PATHS: &[&str] = &["attributes.seeders", "seeders"];
const AUTO_PEERS_PATHS: &[&str] = &[
    "attributes.leechers",
    "leechers",
    "attributes.peers",
    "peers",
];
const AUTO_GRABS_PATHS: &[&str] = &[
    "attributes.completed",
    "attributes.times_completed",
    "attributes.grabs",
    "completed",
    "snatched",
    "grabs",
];
const AUTO_PUBDATE_PATHS: &[&str] = &[
    "attributes.created_at",
    "attributes.uploaded_at",
    "created_at",
    "uploaded_at",
    "pubdate",
    "published",
    "uploadTime",
    "upload_time",
    "time",
    "date",
];
const AUTO_IMDB_PATHS: &[&str] = &[
    "attributes.imdb",
    "attributes.imdb_id",
    "imdb",
    "imdbid",
    "imdb_id",
];
const AUTO_LABEL_PATHS: &[&str] = &[
    "attributes.category",
    "category",
    "attributes.tags",
    "tags",
    "attributes.labels",
    "labels",
];
const AUTO_HR_PATHS: &[&str] = &[
    "attributes.hit_and_run",
    "hit_and_run",
    "hitandrun",
    "attributes.hit_and_run_required",
];
const AUTO_UPLOAD_FACTOR_PATHS: &[&str] = &[
    "attributes.uploadvolumefactor",
    "uploadvolumefactor",
    "attributes.upload_volume_factor",
    "upload_volume_factor",
];
const AUTO_DOWNLOAD_FACTOR_PATHS: &[&str] = &[
    "attributes.downloadvolumefactor",
    "downloadvolumefactor",
    "attributes.download_volume_factor",
    "download_volume_factor",
];
const AUTO_VOLUME_PATHS: &[&str] = &[
    "attributes.volume_factor",
    "volume_factor",
    "attributes.volumefactor",
    "volumefactor",
];
const AUTO_FREELEECH_PATHS: &[&str] = &[
    "attributes.freeleech",
    "freeleech",
    "attributes.is_freeleech",
    "is_freeleech",
    "isFreeleech",
    "attributes.isFreeleech",
];
const AUTO_DOUBLEUP_PATHS: &[&str] = &[
    "attributes.doubleup",
    "doubleup",
    "attributes.double_up",
    "double_up",
    "isDoubleUp",
    "attributes.isDoubleUp",
    "attributes.is_double_up",
];

fn json_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "$" || trimmed == "$." {
        return Some(value);
    }
    let path = trimmed.strip_prefix("$.").unwrap_or(trimmed);
    let mut current = value;
    for segment in path.split('.') {
        if segment.is_empty() {
            continue;
        }
        match current {
            Value::Object(map) => current = map.get(segment)?,
            Value::Array(items) => {
                let index: usize = segment.parse().ok()?;
                current = items.get(index)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn value_to_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0 && *value < u64::MAX as f64)
                .map(|value| value.round() as u64)
        }),
        Value::String(text) => parse_size_value(text),
        _ => None,
    }
}

fn value_to_u32(value: &Value) -> Option<u32> {
    value_to_u64(value).map(|value| u32::try_from(value).unwrap_or(u32::MAX))
}

fn value_to_factor(value: &Value, download: bool) -> Option<f64> {
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0),
        Value::String(text) => parse_factor_text(text, download),
        Value::Bool(true) => Some(if download { 0.0 } else { 2.0 }),
        _ => None,
    }
}

fn value_to_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(number) => number.as_f64().map(|value| value != 0.0),
        Value::String(text) => parse_bool(text),
        _ => None,
    }
}

fn collect_labels(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            for part in text.split([',', '，']) {
                push_label(out, part);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_labels(item, out);
            }
        }
        Value::Object(map) => {
            for key in ["name", "title", "label", "value"] {
                if let Some(Value::String(text)) = map.get(key) {
                    push_label(out, text);
                }
            }
            if let Some(attributes) = map.get("attributes") {
                collect_labels(attributes, out);
            }
            if let Some(data) = map.get("data") {
                collect_labels(data, out);
            }
        }
        _ => {}
    }
}

fn field_value<'a>(
    item: &'a Value,
    mapping: Option<&Map<String, Value>>,
    key: &str,
    auto: &[&str],
) -> Option<&'a Value> {
    if let Some(map) = mapping {
        if let Some(spec) = map.get(key) {
            return match spec {
                Value::String(path) => json_path(item, path),
                Value::Array(paths) => paths.iter().find_map(|path| {
                    let path = path.as_str()?;
                    json_path(item, path).filter(|value| !value.is_null())
                }),
                _ => None,
            };
        }
    }
    for path in auto {
        if let Some(value) = json_path(item, path) {
            if !value.is_null() {
                return Some(value);
            }
        }
    }
    None
}

fn field_labels(item: &Value, mapping: Option<&Map<String, Value>>, auto: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(map) = mapping {
        if let Some(spec) = map.get("labels") {
            match spec {
                Value::String(path) => {
                    if let Some(found) = json_path(item, path) {
                        collect_labels(found, &mut out);
                    }
                }
                Value::Array(paths) => {
                    for path in paths {
                        if let Some(path) = path.as_str() {
                            if let Some(found) = json_path(item, path) {
                                collect_labels(found, &mut out);
                            }
                        }
                    }
                }
                _ => {}
            }
            return out;
        }
    }
    for path in auto {
        if let Some(found) = json_path(item, path) {
            collect_labels(found, &mut out);
        }
    }
    out
}

fn extract_json_item(
    item: &Value,
    mapping: Option<&Map<String, Value>>,
    base_url: &Url,
) -> ParsedTorrent {
    let mut torrent = ParsedTorrent {
        title: field_value(item, mapping, "title", AUTO_TITLE_PATHS)
            .and_then(value_to_string)
            .map(|text| truncate_chars(&normalize_text(&text), MAX_TITLE_CHARS))
            .unwrap_or_default(),
        ..ParsedTorrent::default()
    };
    torrent.description = field_value(item, mapping, "description", AUTO_DESCRIPTION_PATHS)
        .and_then(value_to_string)
        .map(|text| truncate_chars(&normalize_text(&text), MAX_DESCRIPTION_CHARS))
        .unwrap_or_default();
    torrent.enclosure = field_value(item, mapping, "enclosure", AUTO_ENCLOSURE_PATHS)
        .and_then(value_to_string)
        .and_then(|raw| accept_enclosure(base_url, &raw));
    torrent.page_url = field_value(item, mapping, "page_url", AUTO_PAGE_URL_PATHS)
        .and_then(value_to_string)
        .and_then(|raw| resolve_http_link(base_url, &raw));
    torrent.size = field_value(item, mapping, "size", AUTO_SIZE_PATHS)
        .and_then(value_to_u64)
        .unwrap_or(0);
    torrent.seeders = field_value(item, mapping, "seeders", AUTO_SEEDERS_PATHS)
        .and_then(value_to_u32)
        .unwrap_or(0);
    torrent.peers = field_value(item, mapping, "peers", AUTO_PEERS_PATHS)
        .and_then(value_to_u32)
        .unwrap_or(0);
    torrent.grabs = field_value(item, mapping, "grabs", AUTO_GRABS_PATHS)
        .and_then(value_to_u32)
        .unwrap_or(0);
    torrent.pubdate = field_value(item, mapping, "pubdate", AUTO_PUBDATE_PATHS)
        .and_then(value_to_string)
        .map(|text| truncate_chars(&normalize_text(&text), MAX_PUBDATE_CHARS));
    torrent.uploadvolumefactor = field_value(
        item,
        mapping,
        "uploadvolumefactor",
        AUTO_UPLOAD_FACTOR_PATHS,
    )
    .and_then(|value| value_to_factor(value, false));
    torrent.downloadvolumefactor = field_value(
        item,
        mapping,
        "downloadvolumefactor",
        AUTO_DOWNLOAD_FACTOR_PATHS,
    )
    .and_then(|value| value_to_factor(value, true));
    torrent.volume_factor = field_value(item, mapping, "volume_factor", AUTO_VOLUME_PATHS)
        .and_then(value_to_string)
        .map(|text| truncate_chars(&normalize_text(&text), MAX_PROMO_CHARS));
    if torrent.downloadvolumefactor.is_none() {
        if let Some((download, upload)) =
            field_value(item, mapping, "freeleech", AUTO_FREELEECH_PATHS)
                .and_then(|value| flag_factors(value, true))
        {
            torrent.downloadvolumefactor = download;
            if torrent.uploadvolumefactor.is_none() {
                torrent.uploadvolumefactor = upload;
            }
        }
    }
    if torrent.uploadvolumefactor.is_none() {
        if let Some((download, upload)) =
            field_value(item, mapping, "doubleup", AUTO_DOUBLEUP_PATHS)
                .and_then(|value| flag_factors(value, false))
        {
            torrent.uploadvolumefactor = upload;
            if torrent.downloadvolumefactor.is_none() {
                torrent.downloadvolumefactor = download;
            }
        }
    }
    finalize_factors(
        &mut torrent.downloadvolumefactor,
        &mut torrent.uploadvolumefactor,
        &mut torrent.volume_factor,
    );
    torrent.imdbid = field_value(item, mapping, "imdb", AUTO_IMDB_PATHS)
        .and_then(value_to_string)
        .and_then(|text| normalize_imdb(&text));
    torrent.labels = field_labels(item, mapping, AUTO_LABEL_PATHS);
    torrent.hit_and_run = field_value(item, mapping, "hit_and_run", AUTO_HR_PATHS)
        .and_then(value_to_bool)
        .unwrap_or(false);
    torrent
}

fn push_json_items(
    page: &mut ParsedSitePage,
    items: &[Value],
    mapping: Option<&Map<String, Value>>,
    base_url: &Url,
) {
    for item in items {
        if !item.is_object() {
            continue;
        }
        let mut torrent = extract_json_item(item, mapping, base_url);
        if torrent.title.is_empty() {
            torrent.title = truncate_chars(&torrent.description, 120);
        }
        if torrent.title.is_empty() && torrent.enclosure.is_none() && torrent.page_url.is_none() {
            continue;
        }
        if page.items.len() >= MAX_TORRENTS_PER_SITE_PAGE {
            page.truncated = true;
            break;
        }
        page.items.push(torrent);
    }
}

fn locate_items(value: &Value) -> Result<&Vec<Value>, ClientError> {
    if let Some(items) = value.as_array() {
        return Ok(items);
    }
    for path in [
        "data",
        "results",
        "response.results",
        "items",
        "torrents",
        "response.torrents",
        "response.data",
    ] {
        if let Some(Value::Array(items)) = json_path(value, path) {
            return Ok(items);
        }
    }
    Err(ClientError::InvalidResponse(
        "json response has no torrent items array".to_owned(),
    ))
}

fn unit3d_items(value: &Value) -> Option<&Vec<Value>> {
    let items = value.get("data")?.as_array()?;
    if items
        .iter()
        .any(|item| item.get("attributes").is_some_and(Value::is_object))
    {
        Some(items)
    } else {
        None
    }
}

struct GazellePage<'a> {
    groups: &'a Vec<Value>,
    response: Option<&'a Value>,
}

fn gazelle_page(value: &Value) -> Option<GazellePage<'_>> {
    let candidates = [("response.results", Some("response")), ("results", None)];
    for (path, response_path) in candidates {
        if let Some(Value::Array(groups)) = json_path(value, path) {
            let looks_gazelle = groups.is_empty()
                || groups
                    .iter()
                    .any(|group| group.get("torrents").is_some_and(Value::is_array));
            if looks_gazelle {
                let response = response_path.and_then(|path| value.get(path));
                return Some(GazellePage { groups, response });
            }
        }
    }
    None
}

fn gazelle_more_pages(value: &Value, response: Option<&Value>) -> bool {
    for container in [response, Some(value)].into_iter().flatten() {
        let current = container
            .get("currentPage")
            .or_else(|| container.get("current_page"))
            .and_then(Value::as_u64);
        let pages = container
            .get("pages")
            .or_else(|| container.get("totalPages"))
            .and_then(Value::as_u64);
        if let (Some(current), Some(pages)) = (current, pages) {
            return current < pages;
        }
    }
    false
}

fn json_more_pages(value: &Value) -> bool {
    if let Some(meta) = value.get("meta") {
        let current = meta.get("current_page").and_then(Value::as_u64);
        let last = meta.get("last_page").and_then(Value::as_u64);
        if let (Some(current), Some(last)) = (current, last) {
            if current < last {
                return true;
            }
        }
    }
    if value
        .get("links")
        .and_then(|links| links.get("next"))
        .is_some_and(|next| !next.is_null())
    {
        return true;
    }
    if value
        .get("next_page_url")
        .is_some_and(|next| !next.is_null())
    {
        return true;
    }
    gazelle_more_pages(value, value.get("response"))
}

fn push_gazelle_items(page: &mut ParsedSitePage, groups: &[Value], base_url: &Url) {
    'groups: for group in groups {
        let Some(torrents) = group.get("torrents").and_then(Value::as_array) else {
            continue;
        };
        let group_name = group
            .get("groupName")
            .or_else(|| group.get("group_name"))
            .or_else(|| group.get("name"))
            .and_then(value_to_string)
            .map(|text| normalize_text(&text))
            .unwrap_or_default();
        let group_description = group
            .get("description")
            .or_else(|| group.get("wikiBody"))
            .and_then(value_to_string)
            .map(|text| normalize_text(&text))
            .unwrap_or_default();
        let mut group_labels: Vec<String> = Vec::new();
        for key in ["categoryName", "category", "tags"] {
            if let Some(value) = group.get(key) {
                collect_labels(value, &mut group_labels);
            }
        }
        let group_page = group
            .get("groupLink")
            .or_else(|| group.get("url"))
            .or_else(|| group.get("link"))
            .and_then(value_to_string)
            .and_then(|raw| resolve_http_link(base_url, &raw));
        let group_imdb = group
            .get("imdb")
            .or_else(|| group.get("imdbId"))
            .and_then(value_to_string)
            .and_then(|text| normalize_imdb(&text));
        for torrent in torrents {
            let fallback_title = torrent
                .get("filePath")
                .or_else(|| torrent.get("fileName"))
                .and_then(value_to_string)
                .map(|text| normalize_text(&text))
                .unwrap_or_default();
            let title = if group_name.is_empty() {
                fallback_title
            } else {
                group_name.clone()
            };
            if title.is_empty() && torrent.get("download").is_none() {
                continue;
            }
            let mut item = ParsedTorrent {
                title: truncate_chars(&title, MAX_TITLE_CHARS),
                description: truncate_chars(&group_description, MAX_DESCRIPTION_CHARS),
                size: torrent.get("size").and_then(value_to_u64).unwrap_or(0),
                seeders: torrent.get("seeders").and_then(value_to_u32).unwrap_or(0),
                peers: torrent.get("leechers").and_then(value_to_u32).unwrap_or(0),
                grabs: torrent.get("snatched").and_then(value_to_u32).unwrap_or(0),
                enclosure: torrent
                    .get("download")
                    .and_then(value_to_string)
                    .and_then(|raw| accept_enclosure(base_url, &raw)),
                page_url: torrent
                    .get("details")
                    .or_else(|| torrent.get("page_url"))
                    .or_else(|| torrent.get("url"))
                    .and_then(value_to_string)
                    .and_then(|raw| resolve_http_link(base_url, &raw))
                    .or_else(|| group_page.clone()),
                pubdate: torrent
                    .get("uploadTime")
                    .or_else(|| torrent.get("time"))
                    .or_else(|| torrent.get("created_at"))
                    .and_then(value_to_string)
                    .map(|text| truncate_chars(&normalize_text(&text), MAX_PUBDATE_CHARS)),
                ..ParsedTorrent::default()
            };
            item.downloadvolumefactor = torrent
                .get("downloadvolumefactor")
                .and_then(|value| value_to_factor(value, true));
            item.uploadvolumefactor = torrent
                .get("uploadvolumefactor")
                .and_then(|value| value_to_factor(value, false));
            let free = torrent
                .get("isFreeleech")
                .or_else(|| torrent.get("isPersonalFreeleech"))
                .or_else(|| torrent.get("is_freeleech"));
            if item.downloadvolumefactor.is_none() {
                if let Some((download, upload)) = free.and_then(|value| flag_factors(value, true)) {
                    item.downloadvolumefactor = download;
                    if item.uploadvolumefactor.is_none() {
                        item.uploadvolumefactor = upload;
                    }
                }
            }
            let double = torrent
                .get("isDoubleUp")
                .or_else(|| torrent.get("is_double_up"));
            if item.uploadvolumefactor.is_none() {
                if let Some((download, upload)) =
                    double.and_then(|value| flag_factors(value, false))
                {
                    item.uploadvolumefactor = upload;
                    if item.downloadvolumefactor.is_none() {
                        item.downloadvolumefactor = download;
                    }
                }
            }
            item.volume_factor = torrent
                .get("volume_factor")
                .and_then(value_to_string)
                .map(|text| truncate_chars(&normalize_text(&text), MAX_PROMO_CHARS));
            finalize_factors(
                &mut item.downloadvolumefactor,
                &mut item.uploadvolumefactor,
                &mut item.volume_factor,
            );
            item.imdbid = torrent
                .get("imdb")
                .and_then(value_to_string)
                .and_then(|text| normalize_imdb(&text))
                .or_else(|| group_imdb.clone());
            item.labels = group_labels.clone();
            item.hit_and_run = torrent
                .get("hit_and_run")
                .and_then(value_to_bool)
                .unwrap_or(false);
            if page.items.len() >= MAX_TORRENTS_PER_SITE_PAGE {
                page.truncated = true;
                break 'groups;
            }
            page.items.push(item);
        }
    }
}

/// 解析 JSON API 响应为种子列表。
///
/// 自动识别 Unit3D（`data[].attributes` 与 `links`）、Gazelle（`response.results`
/// 或 `results` 的 `groupName` + `torrents[]` 展开）以及通用对象数组；`note`
/// 的 `mapping` 对象可用点路径覆盖字段（`items_path`、`title`、`description`、
/// `enclosure`、`page_url`、`size`、`seeders`、`peers`、`grabs`、`pubdate`、
/// `uploadvolumefactor`、`downloadvolumefactor`、`imdb`、`labels`、
/// `hit_and_run`、`volume_factor`）。缺失/为 null/类型不符的字段按缺省处理，
/// 不会 panic；最多返回 [`MAX_TORRENTS_PER_SITE_PAGE`] 条并置 `truncated`。
/// 结构无法识别（没有条目数组）时返回 [`ClientError::InvalidResponse`]。
pub fn parse_json_torrents(
    value: &Value,
    base_url: &Url,
    note: Option<&Value>,
) -> Result<ParsedSitePage, ClientError> {
    let mapping = note
        .and_then(|value| value.get("mapping"))
        .and_then(Value::as_object);
    let mut page = ParsedSitePage::default();
    if let Some(mapping) = mapping {
        let items = match mapping.get("items_path").and_then(Value::as_str) {
            Some(path) => match json_path(value, path) {
                Some(Value::Array(items)) => items,
                Some(_) => {
                    return Err(ClientError::InvalidResponse(format!(
                        "json items_path `{path}` is not an array"
                    )));
                }
                None => {
                    return Err(ClientError::InvalidResponse(format!(
                        "json items_path `{path}` was not found"
                    )));
                }
            },
            None => locate_items(value)?,
        };
        page.can_continue = json_more_pages(value);
        push_json_items(&mut page, items, Some(mapping), base_url);
        page.can_continue = page.can_continue || page.truncated;
        return Ok(page);
    }
    if let Some(items) = unit3d_items(value) {
        page.can_continue = json_more_pages(value);
        push_json_items(&mut page, items, None, base_url);
        page.can_continue = page.can_continue || page.truncated;
        return Ok(page);
    }
    if let Some(gazelle) = gazelle_page(value) {
        page.can_continue = gazelle_more_pages(value, gazelle.response);
        push_gazelle_items(&mut page, gazelle.groups, base_url);
        page.can_continue = page.can_continue || page.truncated;
        return Ok(page);
    }
    let items = locate_items(value)?;
    page.can_continue = json_more_pages(value);
    push_json_items(&mut page, items, None, base_url);
    page.can_continue = page.can_continue || page.truncated;
    Ok(page)
}

// ---------------------------------------------------------------------------
// 流式 JSON 有界反序列化
// ---------------------------------------------------------------------------

/// 有界反序列化得到的 JSON 值及是否在数组元素上限处发生了截断。
struct BoundedJson {
    value: Value,
    truncated: bool,
}

/// 单次反序列化共享的全局节点数与估算字节预算。
#[derive(Clone, Default)]
struct JsonBudget {
    nodes: Rc<Cell<usize>>,
    bytes: Rc<Cell<usize>>,
}

impl JsonBudget {
    fn new() -> Self {
        Self::default()
    }

    fn charge_node(&self, extra_bytes: usize) -> Result<(), String> {
        let nodes = self.nodes.get().saturating_add(1);
        if nodes > MAX_JSON_NODES {
            return Err("json node budget exceeded".to_owned());
        }
        let bytes = self
            .bytes
            .get()
            .saturating_add(JSON_NODE_OVERHEAD_BYTES)
            .saturating_add(extra_bytes);
        if bytes > MAX_JSON_ESTIMATED_BYTES {
            return Err("json estimated byte budget exceeded".to_owned());
        }
        self.nodes.set(nodes);
        self.bytes.set(bytes);
        Ok(())
    }

    fn charge_bytes(&self, extra_bytes: usize) -> Result<(), String> {
        let bytes = self.bytes.get().saturating_add(extra_bytes);
        if bytes > MAX_JSON_ESTIMATED_BYTES {
            return Err("json estimated byte budget exceeded".to_owned());
        }
        self.bytes.set(bytes);
        Ok(())
    }
}

/// 带深度限制、全局预算、逐层构造 `Value` 的反序列化种子。
#[derive(Clone)]
struct BoundedSeed {
    depth: usize,
    budget: JsonBudget,
}

impl<'de> DeserializeSeed<'de> for BoundedSeed {
    type Value = BoundedJson;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH {
            return Err(de::Error::custom("json nesting is too deep"));
        }
        deserializer.deserialize_any(BoundedVisitor { seed: self })
    }
}

struct BoundedVisitor {
    seed: BoundedSeed,
}

impl<'de> Visitor<'de> for BoundedVisitor {
    type Value = BoundedJson;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::Bool(value),
            truncated: false,
        })
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::Number(value.into()),
            truncated: false,
        })
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::Number(value.into()),
            truncated: false,
        })
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        let number = serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number);
        Ok(BoundedJson {
            value: number,
            truncated: false,
        })
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed
            .budget
            .charge_node(value.len())
            .map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::String(value.to_owned()),
            truncated: false,
        })
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed
            .budget
            .charge_node(value.len())
            .map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::String(value),
            truncated: false,
        })
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::Null,
            truncated: false,
        })
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        Ok(BoundedJson {
            value: Value::Null,
            truncated: false,
        })
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        BoundedSeed {
            depth: self.seed.depth + 1,
            budget: self.seed.budget,
        }
        .deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        let child = BoundedSeed {
            depth: self.seed.depth + 1,
            budget: self.seed.budget.clone(),
        };
        let mut items: Vec<Value> = Vec::new();
        let mut truncated = false;
        loop {
            if items.len() < MAX_TORRENTS_PER_SITE_PAGE {
                match seq.next_element_seed(child.clone())? {
                    Some(element) => {
                        truncated |= element.truncated;
                        items.push(element.value);
                    }
                    None => break,
                }
            } else {
                match seq.next_element_seed(BoundedSkipSeed { depth: child.depth })? {
                    Some(()) => truncated = true,
                    None => break,
                }
            }
        }
        Ok(BoundedJson {
            value: Value::Array(items),
            truncated,
        })
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.seed.budget.charge_node(0).map_err(de::Error::custom)?;
        let child = BoundedSeed {
            depth: self.seed.depth + 1,
            budget: self.seed.budget.clone(),
        };
        let mut object = Map::new();
        let mut truncated = false;
        let mut keys = 0_usize;
        while let Some(key) = map.next_key::<String>()? {
            keys += 1;
            if keys > MAX_JSON_OBJECT_KEYS {
                return Err(de::Error::custom("json object has too many keys"));
            }
            self.seed
                .budget
                .charge_bytes(key.len())
                .map_err(de::Error::custom)?;
            let value = map.next_value_seed(child.clone())?;
            truncated |= value.truncated;
            object.insert(key, value.value);
        }
        Ok(BoundedJson {
            value: Value::Object(object),
            truncated,
        })
    }
}

/// 跳过超出数组元素上限的元素，仍受深度与对象 key 上限约束。
#[derive(Clone, Copy)]
struct BoundedSkipSeed {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for BoundedSkipSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH {
            return Err(de::Error::custom("json nesting is too deep"));
        }
        deserializer.deserialize_any(BoundedSkipVisitor { depth: self.depth })
    }
}

struct BoundedSkipVisitor {
    depth: usize,
}

impl<'de> Visitor<'de> for BoundedSkipVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        BoundedSkipSeed {
            depth: self.depth + 1,
        }
        .deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let child = BoundedSkipSeed {
            depth: self.depth + 1,
        };
        while seq.next_element_seed(child)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let child = BoundedSkipSeed {
            depth: self.depth + 1,
        };
        let mut keys = 0_usize;
        while map.next_key_seed(child)?.is_some() {
            keys += 1;
            if keys > MAX_JSON_OBJECT_KEYS {
                return Err(de::Error::custom("json object has too many keys"));
            }
            map.next_value_seed(child)?;
        }
        Ok(())
    }
}

/// 流式解析 JSON API 响应为种子列表（反序列化阶段即有界）。
///
/// 与 [`parse_json_torrents`] 的差别：
/// - 直接在字节流上反序列化，不先构造完整的 `serde_json::Value` 树；
/// - 任意数组最多保留 500 个元素，超出的元素用带深度/对象 key 上限的跳过
///   visitor 丢弃（不构造 `Value`）并置 `truncated`（条目同样被限制在
///   [`MAX_TORRENTS_PER_SITE_PAGE`]）；
/// - 容器嵌套深度超过 64 或单个对象 key 超过 512 时返回
///   [`ClientError::InvalidResponse`]；
/// - 非法 JSON 与尾随垃圾同样返回 [`ClientError::InvalidResponse`]。
///
/// 条目提取、Unit3D / Gazelle / 自定义 `mapping` 的识别与
/// [`parse_json_torrents`] 完全一致。
pub fn parse_json_torrents_streaming(
    bytes: &[u8],
    base_url: &Url,
    note: Option<&Value>,
) -> Result<ParsedSitePage, ClientError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let bounded = BoundedSeed {
        depth: 1,
        budget: JsonBudget::new(),
    }
    .deserialize(&mut deserializer)
    .map_err(|error| {
        ClientError::InvalidResponse(format!("site returned invalid json: {error}"))
    })?;
    deserializer.end().map_err(|error| {
        ClientError::InvalidResponse(format!("site returned invalid json: {error}"))
    })?;
    let mut page = parse_json_torrents(&bounded.value, base_url, note)?;
    if bounded.truncated {
        page.truncated = true;
        page.can_continue = true;
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn site(url: &str, note: Option<Value>) -> SiteRecord {
        SiteRecord {
            id: 1,
            name: "Unit Site".to_owned(),
            domain: "tracker.test".to_owned(),
            url: url.to_owned(),
            priority: 1,
            rss: None,
            cookie: None,
            ua: None,
            apikey: None,
            token: None,
            filter: None,
            note,
            limit_interval: None,
            limit_count: None,
            limit_seconds: None,
            timeout: 10,
            is_active: true,
            updated_at: 0,
        }
    }

    fn build(site_url: &str, search_path: &str) -> Result<Url, ClientError> {
        let note = json!({ "search_path": search_path });
        build_page_url(
            &site(site_url, Some(note.clone())),
            PageKind::Html,
            Some("alpha"),
            None,
            None,
            1,
            Some(&note),
        )
    }

    #[test]
    fn build_page_url_allows_same_origin_and_standard_upgrade() {
        let same = build("https://tracker.test", "/torrents.php?search={keyword}")
            .expect("same-origin relative path is allowed");
        assert_eq!(same.host_str(), Some("tracker.test"));
        assert_eq!(same.scheme(), "https");

        let relative = build("https://tracker.test", "torrents.php?search={keyword}")
            .expect("relative path is allowed");
        assert_eq!(relative.path(), "/torrents.php");

        let absolute = build(
            "https://tracker.test",
            "https://tracker.test/torrents.php?search={keyword}",
        )
        .expect("same-origin absolute url is allowed");
        assert_eq!(
            absolute.as_str(),
            "https://tracker.test/torrents.php?search=alpha&page=2"
        );

        let upgraded = build(
            "http://tracker.test",
            "https://tracker.test/torrents.php?search={keyword}",
        )
        .expect("http:80 to https:443 upgrade is allowed");
        assert_eq!(upgraded.scheme(), "https");
        assert_eq!(upgraded.port_or_known_default(), Some(443));

        let explicit_default = build(
            "https://tracker.test:443",
            "https://tracker.test/torrents.php?search={keyword}",
        )
        .expect("explicit default port matches same origin");
        assert_eq!(explicit_default.host_str(), Some("tracker.test"));
    }

    #[test]
    fn path_secret_collection_registers_embedded_query_values() {
        let mut secrets = Vec::new();
        push_path_secret(&mut secrets, "token=SECRET42");
        assert!(secrets.iter().any(|value| value == "token"));
        assert!(secrets.iter().any(|value| value == "SECRET42"));

        let mut encoded = Vec::new();
        push_path_secret(&mut encoded, "token=SECRET%34%32");
        assert!(encoded.iter().any(|value| value == "SECRET42"));
        assert!(!encoded.iter().any(|value| value == "SECRET%34%32"));

        let mut plain = Vec::new();
        push_path_secret(&mut plain, "torrents.php");
        push_path_secret(&mut plain, "12345");
        push_path_secret(&mut plain, "token=");
        assert!(!plain.iter().any(|value| value == "torrents.php"));
        assert!(!plain.iter().any(|value| value == "12345"));
        assert!(plain.iter().any(|value| value == "token"));
    }

    #[test]
    fn build_page_url_rejects_cross_origin_downgrades_and_other_ports() {
        let rejected = [
            (
                "https://tracker.test",
                "http://tracker.test/torrents.php?search={keyword}",
            ),
            (
                "https://tracker.test",
                "https://evil.test/torrents.php?search={keyword}",
            ),
            (
                "http://tracker.test",
                "https://tracker.test:8443/torrents.php?search={keyword}",
            ),
            (
                "http://tracker.test:8080",
                "https://tracker.test:8080/torrents.php?search={keyword}",
            ),
            (
                "http://tracker.test:8080",
                "http://tracker.test:9090/torrents.php?search={keyword}",
            ),
            (
                "http://tracker.test",
                "http://tracker.test:8080/torrents.php?search={keyword}",
            ),
            (
                "https://tracker.test",
                "https://user:pass@tracker.test/torrents.php?search={keyword}",
            ),
        ];
        for (site_url, search_path) in rejected {
            let error = build(site_url, search_path)
                .expect_err("cross-origin or downgraded url must be rejected");
            assert!(
                matches!(error, ClientError::Config(_)),
                "{site_url} + {search_path} must be a config error, got {error:?}"
            );
        }
    }

    #[test]
    fn html_attribute_prescan_rejects_two_thousand_attributes_fast() {
        let mut html = String::from("<div");
        for index in 0..2000 {
            html.push_str(&format!(" a{index}"));
        }
        html.push('>');
        let started = std::time::Instant::now();
        let error = prescan_html(&html).expect_err("excessive attributes must be rejected");
        let elapsed = started.elapsed();
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error: {error:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "attribute prescan took too long: {elapsed:?}"
        );
    }

    #[test]
    fn html_attribute_prescan_rejects_more_than_page_total() {
        let mut html = String::new();
        for _ in 0..2000 {
            html.push_str("<div");
            for index in 0..51 {
                html.push_str(&format!(" a{index}"));
            }
            html.push('>');
        }
        let error = prescan_html(&html).expect_err("total attributes must be bounded");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn html_attribute_prescan_is_quote_aware() {
        let html = "<div data-x=\"> not a tag <span a=1>\" title='ok'>";
        prescan_html(html).expect("quoted angle brackets are not new tags");
        let mut quoted = String::from("<div title='");
        for _ in 0..100 {
            quoted.push_str(" a=1");
        }
        quoted.push_str("'>");
        prescan_html(&quoted).expect("quoted attribute names are not counted");
    }

    fn nested_json(depth: usize, width: usize) -> String {
        if depth == 0 {
            "[]".to_owned()
        } else {
            let child = nested_json(depth - 1, width);
            let items = vec![child; width].join(",");
            format!("[{items}]")
        }
    }

    #[test]
    fn streaming_json_budget_rejects_nested_array_amplification() {
        let payload = nested_json(3, 30);
        let base = Url::parse("https://tracker.test/").expect("base url");
        let error = parse_json_torrents_streaming(payload.as_bytes(), &base, None)
            .expect_err("nested arrays must exhaust the global node budget");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn streaming_json_budget_rejects_oversized_string_bytes() {
        let payload = format!("{{\"data\":\"{}\"}}", "x".repeat(9 * 1024 * 1024));
        let base = Url::parse("https://tracker.test/").expect("base url");
        let error = parse_json_torrents_streaming(payload.as_bytes(), &base, None)
            .expect_err("oversized JSON string must exhaust the byte budget");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error: {error:?}"
        );
    }

    fn html_with_many_attributes(count: usize) -> String {
        let mut html = String::from("<div");
        for index in 0..count {
            html.push_str(&format!(" a{index}"));
        }
        html.push('>');
        html
    }

    fn assert_fast_attribute_rejection(html: &str, label: &str) {
        let started = std::time::Instant::now();
        let error = prescan_html(html).expect_err(label);
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{label}: unexpected error {error:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "{label}: prescan took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn html_prescan_rejects_script_comment_breakout_bypass() {
        let html = format!(
            "<script>var x=\"<!--\";</script>{}",
            html_with_many_attributes(8000)
        );
        assert_fast_attribute_rejection(&html, "script comment breakout");
    }

    #[test]
    fn html_prescan_rejects_style_comment_breakout_bypass() {
        let html = format!(
            "<style>/* <!-- */</style>{}",
            html_with_many_attributes(8000)
        );
        assert_fast_attribute_rejection(&html, "style comment breakout");
    }

    #[test]
    fn html_prescan_rejects_abrupt_comment_close_bypass() {
        let html = format!("<!-->{}", html_with_many_attributes(8000));
        assert_fast_attribute_rejection(&html, "abrupt <!--> comment close");
    }

    #[test]
    fn html_prescan_rejects_abrupt_comment_dash_close_bypass() {
        let html = format!("<!--->{}", html_with_many_attributes(8000));
        assert_fast_attribute_rejection(&html, "abrupt <!---> comment close");
    }

    #[test]
    fn html_prescan_rejects_comment_bang_close_bypass() {
        let html = format!("<!-- x --!>{}", html_with_many_attributes(8000));
        assert_fast_attribute_rejection(&html, "--!> comment close");
    }

    fn pseudo_attributes(count: usize) -> String {
        let mut html = String::from("<div");
        for index in 0..count {
            html.push_str(&format!(" a{index}"));
        }
        html.push('>');
        html
    }

    #[test]
    fn html_prescan_allows_script_pseudo_attributes() {
        let html = format!("<script>const tpl = '{}';</script>", pseudo_attributes(99));
        prescan_html(&html).expect("script raw text must not count pseudo tags");
    }

    #[test]
    fn html_prescan_allows_style_pseudo_attributes() {
        let html = format!(
            "<style>.x {{ content: '{}'; }}</style>",
            pseudo_attributes(99)
        );
        prescan_html(&html).expect("style raw text must not count pseudo tags");
    }

    #[test]
    fn html_prescan_allows_textarea_pseudo_attributes() {
        let html = format!("<textarea>{}</textarea>", pseudo_attributes(99));
        prescan_html(&html).expect("textarea RCDATA must not count pseudo tags");
    }
    #[test]
    fn raw_has_page_href_is_linear_on_malicious_href_repeats() {
        let mut html = String::from(
            r#"<!DOCTYPE html><html><body><table class="torrents" id="torrenttable"><thead><tr class="colhead"><th>Type</th><th>Name</th><th>Size</th></tr></thead><tbody><tr class="colhead"><td>Type</td><td>Name</td><td>Size</td><td>S</td><td>L</td><td>C</td><td>Time</td></tr><tr><td class="rowfollow"><input type="checkbox" name="id[]" value="42"/></td><td class="rowfollow"><a href="?cat=401">Movies</a></td><td class="rowfollow"><a href="details.php?id=42&amp;hit=1" title="Big Movie 2024 1080p">Big Movie 2024 1080p</a></td><td class="rowfollow"><a href="download.php?id=42">Download</a></td></tr></tbody></table><div title=""#,
        );
        while html.len() < 1024 * 1024 {
            html.push_str("href=href=");
        }
        html.push_str("\"></div></body></html>");
        let started = std::time::Instant::now();
        let page = parse_nexusphp_html(
            &html,
            &Url::parse("https://tracker.test/").expect("base url parses"),
            None,
        )
        .expect("malicious html still parses");
        let elapsed = started.elapsed();
        assert_eq!(page.items.len(), 1, "valid torrent row must survive filler");
        assert!(
            !page.can_continue,
            "href= inside another attribute value is not pagination"
        );
        let limit = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(1_000)
        } else {
            std::time::Duration::from_millis(50)
        };
        assert!(
            elapsed < limit,
            "raw href prescan took too long: {elapsed:?}"
        );
    }

    #[test]
    fn raw_has_page_href_ignores_href_inside_other_attribute_values() {
        assert!(raw_has_page_href("<a href=\"?page=2\">next</a>"));
        assert!(raw_has_page_href("<a href = '?page=3&x=1'>next</a>"));
        assert!(!raw_has_page_href(
            "<a title=\"href=?page=2\">not a link</a>"
        ));
        assert!(!raw_has_page_href("<a data-href=\"?page=2\">not href</a>"));
    }

    fn build_with_keyword(
        site_url: &str,
        search_path: &str,
        keyword: &str,
    ) -> Result<Url, ClientError> {
        let note = json!({ "search_path": search_path });
        build_page_url(
            &site(site_url, Some(note.clone())),
            PageKind::Html,
            Some(keyword),
            None,
            None,
            1,
            Some(&note),
        )
    }

    #[test]
    fn path_placeholders_reject_dot_segments_and_separators() {
        let template = "/search/{keyword}/list?page={page}";
        for keyword in [
            ".", "..", "foo/bar", "foo\\bar", "..%2fetc", "%2e%2e", "a%5cb",
        ] {
            let error = build_with_keyword("https://tracker.test", template, keyword)
                .expect_err("path placeholder traversal must be rejected");
            assert!(
                matches!(error, ClientError::Config(_)),
                "unexpected error for {keyword}: {error:?}"
            );
        }
        // 查询串里的同名占位符不受路径段限制。
        let query_only = build_with_keyword(
            "https://tracker.test",
            "/torrents.php?search={keyword}&page={page}",
            "..",
        )
        .expect("query placeholder may contain dots");
        assert!(query_only.as_str().contains("search=.."));
        let note = json!({ "search_path": "/search/{cat}/list?page={page}" });
        let error = build_page_url(
            &site("https://tracker.test", Some(note.clone())),
            PageKind::Html,
            None,
            None,
            Some(".."),
            1,
            Some(&note),
        )
        .expect_err("cat path placeholder traversal must be rejected");
        assert!(matches!(error, ClientError::Config(_)));
    }

    #[test]
    fn query_secret_collection_skips_non_credential_fields_and_short_values() {
        let mut secrets = Vec::new();
        collect_url_secrets(
            "https://tracker.test/torrents.php?search=a&page=1&sort=desc&limit=100",
            &mut secrets,
        );
        assert!(
            secrets.is_empty(),
            "non-credential values registered: {secrets:?}"
        );

        let mut secrets = Vec::new();
        collect_url_secrets(
            "https://tracker.test/torrents.php?search=a&page=1&passkey=LONGPASSKEY42&uid=12345",
            &mut secrets,
        );
        assert!(secrets.iter().any(|value| value == "LONGPASSKEY42"));
        assert!(secrets.iter().any(|value| value == "12345"));
        assert!(!secrets.iter().any(|value| value == "a"));
        assert!(!secrets.iter().any(|value| value == "1"));

        let mut secrets = Vec::new();
        collect_url_secrets(
            "https://tracker.test/torrents.php?token=abc&api_key=123",
            &mut secrets,
        );
        assert!(
            secrets.is_empty(),
            "too-short sensitive values registered: {secrets:?}"
        );
    }
}
