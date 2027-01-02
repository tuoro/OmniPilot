use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use url::{Host, Url};

use crate::error::ClientError;
use crate::redact::{redact_exact_secrets, redact_secrets_in_text};
use crate::site_control::{SiteControlRegistry, SiteControlState, SiteRateLimits};
use crate::url_safety::same_origin_or_standard_upgrade;

/// 单个响应体允许的最大字节数（4 MiB）。
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 默认全局并发上限。
pub const DEFAULT_GLOBAL_CONCURRENCY: usize = 16;
/// 默认单数据源并发上限。
pub const DEFAULT_PER_SOURCE_CONCURRENCY: usize = 8;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_MESSAGE_CHARS: usize = 256;
/// 进入脱敏流程的响应体窗口上限：只取前 64 KiB（UTF-8 安全边界），避免 4 MiB
/// 响应体在摘要路径上被整段复制/脱敏放大。
const MAX_REDACT_WINDOW_BYTES: usize = 64 * 1024;
const MAX_IDLE_CONNECTIONS_PER_HOST: usize = 8;
const MAX_REDIRECTS: usize = 5;

/// 已知的媒体数据源（用于固定大小的并发信号量映射，禁止任意字符串增长）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// TMDB。
    Tmdb,
    /// 豆瓣。
    Douban,
    /// 站点（站点 GET 请求共用同一并发信号量）。
    Site,
    /// 下载器（qBittorrent / Transmission RPC 共用同一并发信号量）。
    Downloader,
    /// 媒体服务器（Emby / Jellyfin / Plex 共用同一并发信号量）。
    MediaServer,
    /// MusicBrainz（音乐刮削，独立并发信号量）。
    MusicBrainz,
    /// TheAudioDB（音乐刮削，独立并发信号量）。
    AudioDb,
    /// 外部 Webhook / 通知 / 字幕抓取（共享同一并发信号量）。
    External,
}

impl ProviderKind {
    /// 日志/错误信息中使用的固定名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Douban => "douban",
            Self::Site => "site",
            Self::Downloader => "downloader",
            Self::MediaServer => "media_server",
            Self::MusicBrainz => "musicbrainz",
            Self::AudioDb => "audiodb",
            Self::External => "external",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Tmdb => 0,
            Self::Douban => 1,
            Self::Site => 2,
            Self::Downloader => 3,
            Self::MediaServer => 4,
            Self::MusicBrainz => 5,
            Self::AudioDb => 6,
            Self::External => 7,
        }
    }
}

/// 校验 `base_url`：必须是绝对 `http`/`https` URL，带主机名，且不含 userinfo、
/// query 或 fragment。失败时返回 [`ClientError::Config`]，错误信息不回显原始 URL。
pub fn validate_base_url(raw: &str) -> Result<(), ClientError> {
    if raw.chars().any(char::is_control) {
        return Err(ClientError::Config(
            "base_url must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config("base_url must not be empty".to_owned()));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|error| ClientError::Config(format!("invalid base_url: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ClientError::Config(
            "base_url scheme must be http or https".to_owned(),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ClientError::Config(
            "base_url must include a host".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ClientError::Config(
            "base_url must not contain userinfo".to_owned(),
        ));
    }
    if parsed.query().is_some() {
        return Err(ClientError::Config(
            "base_url must not contain a query string".to_owned(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(ClientError::Config(
            "base_url must not contain a fragment".to_owned(),
        ));
    }
    // Url 会把 `http://@host` 这类空 userinfo 规范化掉，这里直接检查 authority。
    let authority = trimmed
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(ClientError::Config(
            "base_url must not contain userinfo".to_owned(),
        ));
    }
    Ok(())
}

/// 重定向目标是否允许：严格同源（scheme/host/port 一致），唯一例外是
/// `http:80 → https:443` 标准升级；同 host 不同端口、HTTPS → HTTP 降级一律拒绝。
/// 判定委托给 [`same_origin_or_standard_upgrade`]。
pub(crate) fn redirect_allowed(previous: &Url, next: &Url) -> bool {
    same_origin_or_standard_upgrade(previous, next)
}

/// 共享的 HTTP 传输层。
///
/// 内部复用同一个 `reqwest::Client`（rustls、gzip、brotli、连接池、连接/请求
/// 超时、严格同源的重定向（仅允许 `http:80 → https:443` 标准升级）），并在每次
/// 网络请求外层同时受按数据源信号量与全局信号量约束（先取按数据源许可，再取
/// 全局许可，避免一个数据源
/// 占满全局许可后阻塞其它数据源）。响应体以流式分块读取：`Content-Length`
/// 超限立即拒绝，累计超过 [`MAX_RESPONSE_BYTES`] 时中止并返回
/// [`ClientError::ResponseTooLarge`]，不会无界缓冲。
#[derive(Clone)]
pub struct HttpClient {
    inner: Arc<HttpClientInner>,
}

struct HttpClientInner {
    client: Client,
    global: Arc<Semaphore>,
    per_source: [Arc<Semaphore>; 8],
    controls: Arc<SiteControlRegistry>,
    downloader_controls: Arc<crate::downloader::DownloaderControlRegistry>,
    media_server_controls: Arc<crate::media_server::MediaServerControlRegistry>,
    max_response_bytes: usize,
}

/// 一次请求持有的许可；字段按声明顺序析构（先还全局、再还按数据源）。
struct HttpPermits {
    _global: OwnedSemaphorePermit,
    _source: Option<OwnedSemaphorePermit>,
}

/// 一次站点请求持有的许可；字段按声明顺序析构（全局 → 站点数据源 → 单站点）。
struct SitePermits {
    _global: OwnedSemaphorePermit,
    _source: OwnedSemaphorePermit,
    _site: OwnedSemaphorePermit,
}

/// 站点 GET 请求参数。
///
/// 凭据字段既用于组装请求头，也会与 `secrets` 一起用于错误信息精确脱敏。
#[derive(Clone)]
pub struct SiteHttpRequest<'a> {
    /// 站点 ID（熔断器、限流器与信号量按它隔离）。
    pub site_id: i64,
    /// 已校验的绝对 `http`/`https` 地址。
    pub url: &'a Url,
    /// 站点 Cookie 请求头。
    pub cookie: Option<&'a str>,
    /// 站点 User-Agent。
    pub user_agent: Option<&'a str>,
    /// 站点 API Key（`X-API-Key` 请求头）。
    pub apikey: Option<&'a str>,
    /// 站点 Token（`Authorization: Bearer <token>` 请求头）。
    pub token: Option<&'a str>,
    /// 额外请求头。
    pub extra_headers: &'a [(&'a str, &'a str)],
    /// 本次请求的总超时预算（包含限流等待与信号量等待）。
    pub timeout: Duration,
    /// 站点流控配置。
    pub limits: SiteRateLimits,
    /// 额外需要脱敏的凭据（例如 RSS 地址中的 token）。
    pub secrets: &'a [&'a str],
}

impl fmt::Debug for SiteHttpRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // URL 查询串可能携带 RSS passkey，额外请求头也可能携带凭据，Debug 一律不输出原文。
        let redacted_presence = |value: Option<&str>| value.map(|_| omni_core::REDACTED);
        let header_keys: Vec<&str> = self.extra_headers.iter().map(|(key, _)| *key).collect();
        let secret_count = self.secrets.len();
        f.debug_struct("SiteHttpRequest")
            .field("site_id", &self.site_id)
            .field("url", &omni_core::REDACTED)
            .field("cookie", &redacted_presence(self.cookie))
            .field("user_agent", &redacted_presence(self.user_agent))
            .field("apikey", &redacted_presence(self.apikey))
            .field("token", &redacted_presence(self.token))
            .field("extra_header_keys", &header_keys)
            .field("timeout", &self.timeout)
            .field("limits", &self.limits)
            .field("secret_count", &secret_count)
            .finish()
    }
}

/// 站点 GET 的成功响应（仅 2xx 会返回）。
#[derive(Clone)]
pub struct SiteHttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 跟随重定向后的最终 URL。
    pub final_url: Url,
    /// 响应 `Content-Type` 头。
    pub content_type: Option<String>,
    /// 响应体（受 4 MiB 流式上限约束）。
    pub body: Vec<u8>,
}

impl fmt::Debug for SiteHttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 最终 URL 的查询串可能携带 RSS passkey，响应体也可能回显登录凭据。
        f.debug_struct("SiteHttpResponse")
            .field("status", &self.status)
            .field("final_url", &omni_core::REDACTED)
            .field("content_type", &self.content_type)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// 下载器 HTTP 请求方法（只支持 GET / POST）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// GET。
    Get,
    /// POST。
    Post,
}

/// 下载器 RPC 请求。
///
/// `Debug` 只输出方法、下载器 ID、请求头名称与请求体长度；URL、请求头值与
/// 请求体（可能含 password/凭据表单）一律不输出。
pub struct DownloaderHttpRequest<'a> {
    /// 下载器主键（只用于错误标签）。
    pub downloader_id: i64,
    /// 调用方客户端自己持有的控制状态（并发、熔断与会话缓存）。
    pub control: &'a crate::downloader::DownloaderControlState,
    /// 请求方法。
    pub method: HttpMethod,
    /// 目标 URL（同源重定向由共享客户端强制）。
    pub url: &'a Url,
    /// 请求头（`Cookie` / `Authorization` 等敏感值会自动纳入错误脱敏）。
    pub headers: &'a [(&'a str, &'a str)],
    /// 请求体原始字节。
    pub body: Option<&'a [u8]>,
    /// 本次请求的总超时预算（含单下载器/数据源/全局信号量等待）。
    pub timeout: Duration,
    /// 额外需要脱敏的凭据（password、会话 ID、认证头等）。
    pub secrets: &'a [&'a str],
    /// 后台只读/限速检查绕过共享熔断器（失败由调用方自己的退避处理）。
    pub bypass_breaker: bool,
    /// 本次请求的响应体上限；`None` 使用共享客户端默认的 4 MiB 上限。
    pub max_response_bytes: Option<usize>,
}

impl fmt::Debug for DownloaderHttpRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(name, _)| *name).collect();
        f.debug_struct("DownloaderHttpRequest")
            .field("downloader_id", &self.downloader_id)
            .field("method", &self.method)
            .field("url", &omni_core::REDACTED)
            .field("header_names", &header_names)
            .field("body_len", &self.body.map_or(0, <[u8]>::len))
            .field("timeout", &self.timeout)
            .field("secret_count", &self.secrets.len())
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

/// 媒体服务器请求。
///
/// `Debug` 只输出方法、服务器 ID、请求头名称与超时；URL（可能含敏感查询串）、
/// 请求头值与 `secrets` 一律不输出。认证头必须通过 `headers` 传入，绝不放进 URL。
pub struct MediaServerHttpRequest<'a> {
    /// 媒体服务器主键（隔离并发与熔断）。
    pub server_id: i64,
    /// 请求方法。
    pub method: HttpMethod,
    /// 目标 URL（同源重定向由共享客户端强制）。
    pub url: &'a Url,
    /// 请求头（`X-Emby-Token` / `X-Plex-Token` 等会自动纳入错误脱敏）。
    pub headers: &'a [(&'a str, &'a str)],
    /// 本次请求的总超时预算（含单服务器/数据源/全局信号量等待）。
    pub timeout: Duration,
    /// 额外需要脱敏的凭据（API Key 等）。
    pub secrets: &'a [&'a str],
}

impl fmt::Debug for MediaServerHttpRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(name, _)| *name).collect();
        f.debug_struct("MediaServerHttpRequest")
            .field("server_id", &self.server_id)
            .field("method", &self.method)
            .field("url", &omni_core::REDACTED)
            .field("header_names", &header_names)
            .field("timeout", &self.timeout)
            .field("secret_count", &self.secrets.len())
            .finish()
    }
}

/// 下载器 HTTP 响应（任意 HTTP 状态码都会返回，传输层失败才是 `Err`）。
#[derive(Clone)]
pub struct DownloaderHttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 仅保留白名单响应头（`set-cookie` / `x-transmission-session-id` /
    /// `content-type`），数量与长度均有上限。
    headers: Vec<(String, String)>,
    /// 响应体（受 4 MiB 流式上限约束）。
    pub body: Vec<u8>,
}

impl fmt::Debug for DownloaderHttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloaderHttpResponse")
            .field("status", &self.status)
            .field("header_names", &self.header_names())
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl DownloaderHttpResponse {
    /// 返回首个匹配（大小写不敏感）的响应头值。
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 返回全部匹配（大小写不敏感）的响应头值。
    #[must_use]
    pub fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// 仅返回响应头名称，供 Debug/诊断使用。
    #[must_use]
    pub fn header_names(&self) -> Vec<&str> {
        self.headers.iter().map(|(name, _)| name.as_str()).collect()
    }
}

impl HttpClient {
    /// 创建共享传输层；并发上限至少按 1 生效。
    pub fn new(
        global_concurrency: usize,
        per_source_concurrency: usize,
    ) -> Result<Self, ClientError> {
        let client = Client::builder()
            .use_rustls_tls()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .pool_max_idle_per_host(MAX_IDLE_CONNECTIONS_PER_HOST)
            .pool_idle_timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                let allowed = attempt
                    .previous()
                    .last()
                    .is_some_and(|previous| redirect_allowed(previous, attempt.url()));
                if allowed {
                    attempt.follow()
                } else {
                    attempt.error("redirect to a different host or a https downgrade is blocked")
                }
            }))
            .gzip(true)
            .brotli(true)
            .build()
            .map_err(ClientError::from_reqwest)?;
        let per_source_limit = per_source_concurrency.max(1);
        Ok(Self {
            inner: Arc::new(HttpClientInner {
                client,
                global: Arc::new(Semaphore::new(global_concurrency.max(1))),
                per_source: [
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                    Arc::new(Semaphore::new(per_source_limit)),
                ],
                controls: Arc::new(SiteControlRegistry::new()),
                downloader_controls: Arc::new(crate::downloader::DownloaderControlRegistry::new()),
                media_server_controls: Arc::new(
                    crate::media_server::MediaServerControlRegistry::new(),
                ),
                max_response_bytes: MAX_RESPONSE_BYTES,
            }),
        })
    }

    /// 下载器控制状态注册表（按身份隔离熔断、并发与会话缓存）。
    #[must_use]
    pub fn downloader_controls(&self) -> Arc<crate::downloader::DownloaderControlRegistry> {
        Arc::clone(&self.inner.downloader_controls)
    }

    /// 下载器 RPC 请求：单下载器并发（4）→ 下载器数据源并发 → 全局并发，
    /// 沿用共享客户端的同源重定向与 4 MiB 流式响应上限。
    ///
    /// 任意 HTTP 状态码都会以 [`DownloaderHttpResponse`] 返回，供驱动处理
    /// 401/403/409 等协议握手；传输层错误、超时与响应超限返回 `Err`。所有
    /// 错误文本都会用 `request.secrets` 与敏感请求头的值做精确脱敏。
    pub async fn downloader_request(
        &self,
        request: DownloaderHttpRequest<'_>,
    ) -> Result<DownloaderHttpResponse, ClientError> {
        let state = request.control;
        let secrets = collect_downloader_secrets(&request);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let deadline = Instant::now() + request.timeout;
        let permit = if request.bypass_breaker {
            None
        } else {
            let Some(permit) = state.breaker.try_acquire() else {
                return Err(ClientError::CircuitOpen(format!(
                    "downloader:{}",
                    request.downloader_id
                )));
            };
            Some(permit)
        };
        let outcome = self
            .downloader_request_inner(state, &request, deadline)
            .await;
        if let Some(permit) = permit {
            match &outcome {
                Ok(response) if (200..500).contains(&response.status) => permit.record_success(),
                Ok(_) => permit.record_failure(),
                Err(error) if error.counts_as_provider_failure() => permit.record_failure(),
                Err(_) => {}
            }
        }
        outcome.map_err(|error| error.redact_secrets(&secret_refs))
    }

    async fn downloader_request_inner(
        &self,
        state: &crate::downloader::DownloaderControlState,
        request: &DownloaderHttpRequest<'_>,
        deadline: Instant,
    ) -> Result<DownloaderHttpResponse, ClientError> {
        let downloader_permit =
            acquire_owned_until(&state.semaphore, deadline, "downloader concurrency").await?;
        let source_permit = acquire_owned_until(
            &self.inner.per_source[ProviderKind::Downloader.index()],
            deadline,
            "downloader provider concurrency",
        )
        .await?;
        let global_permit =
            acquire_owned_until(&self.inner.global, deadline, "global http concurrency").await?;
        let _permits = SitePermits {
            _global: global_permit,
            _source: source_permit,
            _site: downloader_permit,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "downloader request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let builder = match request.method {
            HttpMethod::Get => self.inner.client.get(request.url.clone()),
            HttpMethod::Post => self.inner.client.post(request.url.clone()),
        };
        let mut builder = builder.timeout(remaining);
        for (name, value) in request.headers {
            builder = builder.header(*name, *value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body.to_vec());
        }
        let response = builder.send().await.map_err(ClientError::from_reqwest)?;
        let status = response.status().as_u16();
        let headers = collect_response_headers(response.headers());
        let limit = request
            .max_response_bytes
            .unwrap_or(self.inner.max_response_bytes);
        let body = if status < 300 {
            if let Some(length) = response.content_length() {
                if length > limit as u64 {
                    return Err(ClientError::ResponseTooLarge { limit });
                }
            }
            read_limited(response, limit, deadline).await?
        } else {
            let error_limit = limit.min(MAX_REDACT_WINDOW_BYTES);
            read_prefix_limited(response, error_limit, deadline).await
        };
        Ok(DownloaderHttpResponse {
            status,
            headers,
            body,
        })
    }

    /// 媒体服务器控制状态注册表（按 `server_id` 隔离熔断与并发）。
    #[must_use]
    pub fn media_server_controls(&self) -> Arc<crate::media_server::MediaServerControlRegistry> {
        Arc::clone(&self.inner.media_server_controls)
    }

    /// 淘汰单个媒体服务器的熔断/并发状态（配置变更或删除后调用）。
    pub fn evict_media_server(&self, server_id: i64) {
        self.inner.media_server_controls.evict(server_id);
    }

    /// 媒体服务器请求：单服务器并发（4）→ `ProviderKind::MediaServer` 数据源并发 →
    /// 全局并发，独立熔断器、严格同源重定向与 4 MiB 流式响应上限。
    ///
    /// 2xx 返回响应体；非 2xx 返回已精确脱敏并截断的 [`ClientError::Status`]
    /// （404 映射为 [`ClientError::NotFound`]）。所有错误都会用 `request.secrets`
    /// 与敏感请求头的值做精确脱敏。
    pub async fn media_server_request(
        &self,
        request: MediaServerHttpRequest<'_>,
    ) -> Result<Vec<u8>, ClientError> {
        let state = self.inner.media_server_controls.state(request.server_id);
        let Some(permit) = state.breaker.try_acquire() else {
            return Err(ClientError::CircuitOpen(format!(
                "media_server:{}",
                request.server_id
            )));
        };
        let secrets = collect_media_server_secrets(&request);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let deadline = Instant::now() + request.timeout;
        let outcome = self
            .media_server_request_inner(&state, &request, deadline, &secret_refs)
            .await;
        match &outcome {
            Ok(_) => permit.record_success(),
            Err(error) if error.counts_as_provider_failure() => permit.record_failure(),
            Err(_) => {}
        }
        outcome.map_err(|error| error.redact_secrets(&secret_refs))
    }

    async fn media_server_request_inner(
        &self,
        state: &crate::media_server::MediaServerControlState,
        request: &MediaServerHttpRequest<'_>,
        deadline: Instant,
        secrets: &[&str],
    ) -> Result<Vec<u8>, ClientError> {
        let server_permit =
            acquire_owned_until(&state.semaphore, deadline, "media server concurrency").await?;
        let source_permit = acquire_owned_until(
            &self.inner.per_source[ProviderKind::MediaServer.index()],
            deadline,
            "media server provider concurrency",
        )
        .await?;
        let global_permit =
            acquire_owned_until(&self.inner.global, deadline, "global http concurrency").await?;
        let _permits = SitePermits {
            _global: global_permit,
            _source: source_permit,
            _site: server_permit,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "media server request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let builder = match request.method {
            HttpMethod::Get => self.inner.client.get(request.url.clone()),
            HttpMethod::Post => self.inner.client.post(request.url.clone()),
        };
        let mut builder = builder.timeout(remaining);
        for (name, value) in request.headers {
            builder = builder.header(*name, *value);
        }
        let response = builder.send().await.map_err(ClientError::from_reqwest)?;
        let status = response.status();
        let limit = self.inner.max_response_bytes;
        if status.is_success() {
            if let Some(length) = response.content_length() {
                if length > limit as u64 {
                    return Err(ClientError::ResponseTooLarge { limit });
                }
            }
            read_limited(response, limit, deadline).await
        } else {
            let body = read_limited(response, limit, deadline)
                .await
                .unwrap_or_default();
            let message = truncate_for_message(&body, secrets);
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(ClientError::NotFound(format!(
                    "media server returned 404: {message}"
                )));
            }
            Err(ClientError::Status {
                status: status.as_u16(),
                message,
            })
        }
    }

    /// GET 请求并返回 JSON（响应体大小受 4 MiB 上限约束）。
    pub async fn get_json(
        &self,
        provider: ProviderKind,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
    ) -> Result<Value, ClientError> {
        let bytes = self
            .get_bytes(provider, url, headers, timeout, secrets)
            .await?;
        serde_json::from_slice(&bytes).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "{} returned invalid json: {error}",
                provider.as_str()
            ))
        })
    }

    /// GET 请求并返回原始响应体（响应体大小受 4 MiB 上限约束）。
    pub async fn get_bytes(
        &self,
        provider: ProviderKind,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
    ) -> Result<Vec<u8>, ClientError> {
        let deadline = Instant::now() + timeout;
        let permits = self.acquire_until(provider, deadline).await?;
        self.send_get_bytes(provider.as_str(), permits, url, headers, deadline, secrets)
            .await
    }

    /// GET 请求并返回原始响应体，使用预解析并固定的地址建立连接且禁止任何重定向。
    ///
    /// 专用于封面下载：调用方先完成公网地址校验，再把通过校验的 `host` +
    /// `addrs` 死锁到本次临时客户端，杜绝 DNS Rebinding 与 302 跳转内网。
    /// 临时客户端随请求结束释放；并发许可与响应体上限仍复用共享传输层。
    #[allow(clippy::too_many_arguments)]
    pub async fn get_bytes_pinned(
        &self,
        provider: ProviderKind,
        url: &Url,
        host: Option<&str>,
        addrs: &[std::net::SocketAddr],
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
    ) -> Result<Vec<u8>, ClientError> {
        self.get_bytes_pinned_with_limit(
            provider,
            url,
            host,
            addrs,
            headers,
            timeout,
            secrets,
            self.inner.max_response_bytes,
        )
        .await
    }

    /// 与 [`Self::get_bytes_pinned`] 相同，但显式指定本次响应体上限（例如封面下载
    /// 使用 16 MiB 上限）。连接仍固定到已校验地址并禁止任何重定向。
    #[allow(clippy::too_many_arguments)]
    pub async fn get_bytes_pinned_with_limit(
        &self,
        provider: ProviderKind,
        url: &Url,
        host: Option<&str>,
        addrs: &[std::net::SocketAddr],
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
        max_bytes: usize,
    ) -> Result<Vec<u8>, ClientError> {
        let deadline = Instant::now() + timeout;
        let permits = self.acquire_until(provider, deadline).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "http request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let mut builder = Client::builder()
            .use_rustls_tls()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT.min(remaining))
            .timeout(remaining)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .gzip(true)
            .brotli(true);
        if let Some(host) = host {
            builder = builder.resolve_to_addrs(host, addrs);
        }
        let client = builder.build().map_err(ClientError::from_reqwest)?;
        self.send_get_bytes_with_client(
            provider.as_str(),
            permits,
            &client,
            url,
            headers,
            deadline,
            secrets,
            max_bytes,
        )
        .await
    }

    /// 外部不可信 URL 的安全 GET：DNS 解析并固定到本次临时客户端、禁止代理、
    /// 禁止任何重定向、校验目标地址为公网（测试可显式允许私网/环回），响应体
    /// 上限 4 MiB，错误响应体在截断前先按 `secrets` 精确脱敏。
    ///
    /// `allow_private_network` 仅用于测试夹具；生产调用必须传 `false`。
    pub async fn external_get(
        &self,
        label: &str,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
        allow_private_network: bool,
    ) -> Result<Vec<u8>, ClientError> {
        let (status, body) = self
            .external_request_raw(
                ProviderKind::External,
                label,
                HttpMethod::Get,
                url,
                headers,
                None,
                timeout,
                secrets,
                allow_private_network,
            )
            .await?;
        map_external_status(label, status, &body, secrets)
    }

    /// 外部不可信 URL 的安全 POST；安全约束与 [`Self::external_get`] 完全一致。
    #[allow(clippy::too_many_arguments)]
    pub async fn external_post(
        &self,
        label: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
        secrets: &[&str],
        allow_private_network: bool,
    ) -> Result<Vec<u8>, ClientError> {
        let (status, response_body) = self
            .external_request_raw(
                ProviderKind::External,
                label,
                HttpMethod::Post,
                url,
                headers,
                Some(body),
                timeout,
                secrets,
                allow_private_network,
            )
            .await?;
        map_external_status(label, status, &response_body, secrets)
    }

    /// 外部安全 POST，返回真实 HTTP 状态码与有界响应体；网络/配置错误仍返回 Err。
    ///
    /// 调用方不得把响应体直接回显给用户；Webhook 只需读取状态码判断是否重试。
    #[allow(clippy::too_many_arguments)]
    pub async fn external_post_with_status(
        &self,
        label: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
        secrets: &[&str],
        allow_private_network: bool,
    ) -> Result<(u16, Vec<u8>), ClientError> {
        let (status, response_body) = self
            .external_request_raw(
                ProviderKind::External,
                label,
                HttpMethod::Post,
                url,
                headers,
                Some(body),
                timeout,
                secrets,
                allow_private_network,
            )
            .await?;
        if (200..300).contains(&status) {
            Ok((status, response_body))
        } else {
            // 非 2xx 响应体不原样回传：先截断并脱敏，避免调用方误回显凭据。
            let message = truncate_for_message(&response_body, secrets);
            Ok((status, message.into_bytes()))
        }
    }

    /// 指定数据源语义的外部安全 GET + JSON 解析（仍走公网地址固定与禁止重定向）。
    #[allow(clippy::too_many_arguments)]
    pub async fn get_json_external(
        &self,
        provider: ProviderKind,
        label: &str,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
        allow_private_network: bool,
    ) -> Result<Value, ClientError> {
        let (status, body) = self
            .external_request_raw(
                provider,
                label,
                HttpMethod::Get,
                url,
                headers,
                None,
                timeout,
                secrets,
                allow_private_network,
            )
            .await?;
        let body = map_external_status(label, status, &body, secrets)?;
        serde_json::from_slice(&body).map_err(|error| {
            ClientError::InvalidResponse(format!("{label} returned invalid json: {error}"))
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn external_request_raw(
        &self,
        provider: ProviderKind,
        _label: &str,
        method: HttpMethod,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
        secrets: &[&str],
        allow_private_network: bool,
    ) -> Result<(u16, Vec<u8>), ClientError> {
        let deadline = Instant::now() + timeout;
        validate_external_url(url)?;
        let (host, addrs) =
            resolve_public_addrs_until(url, allow_private_network, deadline).await?;
        let _permits = self.acquire_until(provider, deadline).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "external request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let mut builder = Client::builder()
            .use_rustls_tls()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT.min(remaining))
            .timeout(remaining)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .gzip(true)
            .brotli(true);
        if let Some(host) = host.as_deref() {
            builder = builder.resolve_to_addrs(host, &addrs);
        }
        let client = builder.build().map_err(ClientError::from_reqwest)?;
        let mut request = match method {
            HttpMethod::Get => client.get(url.clone()),
            HttpMethod::Post => client.post(url.clone()),
        };
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.body(body.to_vec());
        }
        let response = request
            .timeout(remaining)
            .send()
            .await
            .map_err(ClientError::from_reqwest)?;
        let status = response.status();
        let limit = self.inner.max_response_bytes;
        if let Some(length) = response.content_length() {
            if length > limit as u64 {
                return Err(ClientError::ResponseTooLarge { limit });
            }
        }
        let response_body = read_limited(response, limit, deadline).await?;
        let _ = secrets;
        Ok((status.as_u16(), response_body))
    }

    /// 仅受全局并发信号量约束的 GET（供 CookieCloud 等非数据源调用复用同一传输层）。
    pub(crate) async fn get_bytes_global(
        &self,
        label: &str,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
        secrets: &[&str],
    ) -> Result<Vec<u8>, ClientError> {
        let deadline = Instant::now() + timeout;
        let global_permit =
            acquire_owned_until(&self.inner.global, deadline, "global http concurrency").await?;
        self.send_get_bytes(
            label,
            HttpPermits {
                _global: global_permit,
                _source: None,
            },
            url,
            headers,
            deadline,
            secrets,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_get_bytes(
        &self,
        provider_label: &str,
        permits: HttpPermits,
        url: &Url,
        headers: &[(&str, &str)],
        deadline: Instant,
        secrets: &[&str],
    ) -> Result<Vec<u8>, ClientError> {
        self.send_get_bytes_with_client(
            provider_label,
            permits,
            &self.inner.client,
            url,
            headers,
            deadline,
            secrets,
            self.inner.max_response_bytes,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_get_bytes_with_client(
        &self,
        provider_label: &str,
        _permits: HttpPermits,
        client: &Client,
        url: &Url,
        headers: &[(&str, &str)],
        deadline: Instant,
        secrets: &[&str],
        limit: usize,
    ) -> Result<Vec<u8>, ClientError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "http request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let mut request = client.get(url.clone()).timeout(remaining);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.map_err(ClientError::from_reqwest)?;
        let status = response.status();

        if status.is_success() {
            if let Some(length) = response.content_length() {
                if length > limit as u64 {
                    return Err(ClientError::ResponseTooLarge { limit });
                }
            }
            read_limited(response, limit, deadline).await
        } else {
            let body = read_limited(response, limit, deadline)
                .await
                .unwrap_or_default();
            let message = truncate_for_message(&body, secrets);
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(ClientError::NotFound(format!(
                    "{provider_label} returned 404: {message}"
                )));
            }
            Err(ClientError::Status {
                status: status.as_u16(),
                message,
            })
        }
    }

    /// 两个句柄是否指向同一个底层传输层实例（共享连接池、信号量与站点控制状态）。
    ///
    /// 用于验证全进程只构造了一个 [`HttpClient`]；配置热更新不得重建传输层。
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// 站点控制状态注册表（站点被修改/删除后可调用 [`Self::evict_site`] 淘汰）。
    #[must_use]
    pub fn controls(&self) -> Arc<SiteControlRegistry> {
        Arc::clone(&self.inner.controls)
    }

    /// 淘汰单个站点的熔断/限流/并发状态。
    pub fn evict_site(&self, site_id: i64) {
        self.inner.controls.evict(site_id);
    }

    /// 站点 GET 请求（等价于 `site_get_with(request, Ok)`）。
    ///
    /// 顺序：熔断许可 → 站点限流（在 `timeout` 预算内等待）→ 单站点并发（4）→
    /// 站点数据源并发 → 全局并发 → 发送请求 → 读取响应体。请求带 Cookie /
    /// User-Agent / `X-API-Key` / `Authorization: Bearer <token>` 与额外请求头，
    /// 沿用严格同源（仅允许 `http:80 → https:443` 标准升级）的重定向策略与 4 MiB
    /// 流式响应上限。
    ///
    /// 非 2xx 返回 [`ClientError::Status`]（消息截断并脱敏）。所有错误都会用
    /// `request.secrets` 与凭据类请求头的值做精确脱敏。熔断结算：2xx 与 4xx 记为
    /// 成功（站点健康）；网络错误、5xx、超时、响应超限与非法响应记为失败；本地
    /// 限流等待超时（[`ClientError::RateLimited`]）与并发等待超时不改变熔断状态。
    pub async fn site_get(
        &self,
        request: SiteHttpRequest<'_>,
    ) -> Result<SiteHttpResponse, ClientError> {
        self.site_get_with(request, Ok).await
    }

    /// 站点 GET 请求，并在**仍持有**站点/数据源/全局信号量许可时调用 `parse` 解析响应。
    ///
    /// 解析发生在许可释放之前，因此 `parse` 的同步工作量同样受站点并发（4）约束。
    /// `parse` 返回的错误与 HTTP 层错误一样，都会用 `request.secrets` 与凭据类
    /// 请求头的值做精确脱敏。熔断结算只依据 HTTP 结果：2xx（即使 `parse` 失败）
    /// 与 4xx 记为成功；网络错误、5xx、超时、响应超限与非法响应记为失败。
    pub async fn site_get_with<T, F>(
        &self,
        request: SiteHttpRequest<'_>,
        parse: F,
    ) -> Result<T, ClientError>
    where
        F: FnOnce(SiteHttpResponse) -> Result<T, ClientError>,
    {
        let state = self
            .inner
            .controls
            .state(request.site_id, request.limits.clone());
        let Some(permit) = state.breaker.try_acquire() else {
            return Err(ClientError::CircuitOpen(format!(
                "site:{}",
                request.site_id
            )));
        };
        let secrets = collect_site_secrets(&request);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let deadline = Instant::now() + request.timeout;
        // 外层 Err = HTTP/传输层结果；外层 Ok(Err(..)) = 2xx 但 parse 失败。
        let outcome = self
            .site_get_inner(&state, &request, deadline, &secret_refs, parse)
            .await;
        match &outcome {
            Ok(_) => permit.record_success(),
            Err(error) if error.counts_as_provider_failure() => permit.record_failure(),
            Err(ClientError::Status { status, .. }) if (400..500).contains(status) => {
                permit.record_success();
            }
            // 本地限流/并发等待失败或 3xx 等边缘响应不结算，直接释放许可。
            Err(_) => {}
        }
        let result = match outcome {
            Ok(parsed) => parsed,
            Err(error) => Err(error),
        };
        result.map_err(|error| error.redact_secrets(&secret_refs))
    }

    /// 站点 POST 请求（表单或 JSON 原始字节），沿用站点熔断、限流、并发、同源
    /// 重定向、4 MiB 响应体上限与截断前脱敏。
    pub async fn site_post(
        &self,
        request: SiteHttpRequest<'_>,
        body: &[u8],
        content_type: &str,
    ) -> Result<SiteHttpResponse, ClientError> {
        let state = self
            .inner
            .controls
            .state(request.site_id, request.limits.clone());
        let Some(permit) = state.breaker.try_acquire() else {
            return Err(ClientError::CircuitOpen(format!(
                "site:{}",
                request.site_id
            )));
        };
        let secrets = collect_site_secrets(&request);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let deadline = Instant::now() + request.timeout;
        let outcome = self
            .site_post_inner(&state, &request, deadline, &secret_refs, body, content_type)
            .await;
        match &outcome {
            Ok(_) => permit.record_success(),
            Err(error) if error.counts_as_provider_failure() => permit.record_failure(),
            Err(ClientError::Status { status, .. }) if (400..500).contains(status) => {
                permit.record_success();
            }
            Err(_) => {}
        }
        outcome.map_err(|error| error.redact_secrets(&secret_refs))
    }

    async fn site_post_inner(
        &self,
        state: &SiteControlState,
        request: &SiteHttpRequest<'_>,
        deadline: Instant,
        secrets: &[&str],
        body: &[u8],
        content_type: &str,
    ) -> Result<SiteHttpResponse, ClientError> {
        let rate_reservation = state
            .limiter
            .acquire_reservation(&request.limits, deadline)
            .await?;
        let site_permit =
            acquire_owned_until(&state.semaphore, deadline, "site concurrency").await?;
        let source_permit = acquire_owned_until(
            &self.inner.per_source[ProviderKind::Site.index()],
            deadline,
            "site provider concurrency",
        )
        .await?;
        let global_permit =
            acquire_owned_until(&self.inner.global, deadline, "global http concurrency").await?;
        let _permits = SitePermits {
            _global: global_permit,
            _source: source_permit,
            _site: site_permit,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "site request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let mut builder = self
            .inner
            .client
            .post(request.url.clone())
            .timeout(remaining)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body.to_vec());
        if let Some(cookie) = request.cookie {
            builder = builder.header(reqwest::header::COOKIE, cookie);
        }
        if let Some(user_agent) = request.user_agent {
            builder = builder.header(reqwest::header::USER_AGENT, user_agent);
        }
        if let Some(apikey) = request.apikey {
            builder = builder.header("X-API-Key", apikey);
        }
        if let Some(token) = request.token {
            builder = builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in request.extra_headers {
            builder = builder.header(*name, *value);
        }
        rate_reservation.commit();
        let response = builder.send().await.map_err(ClientError::from_reqwest)?;
        let status = response.status();
        let final_url = response.url().clone();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let limit = self.inner.max_response_bytes;
        if status.is_success() {
            let body = read_limited(response, limit, deadline).await?;
            Ok(SiteHttpResponse {
                status: status.as_u16(),
                final_url,
                content_type,
                body,
            })
        } else {
            let body = read_limited(response, limit, deadline)
                .await
                .unwrap_or_default();
            Err(ClientError::Status {
                status: status.as_u16(),
                message: truncate_for_message(&body, secrets),
            })
        }
    }

    /// 站点请求核心：限流 → 信号量 → 发送 → 读取响应体 → 在许可仍被持有时调用 `parse`。
    ///
    /// 外层 `Err` 表示 HTTP/传输层失败；外层 `Ok(Err(..))` 表示 2xx 但 `parse`
    /// 失败；外层 `Ok(Ok(..))` 表示完整成功。`secrets` 用于在截断前对错误响应体
    /// 做精确脱敏。
    async fn site_get_inner<T, F>(
        &self,
        state: &SiteControlState,
        request: &SiteHttpRequest<'_>,
        deadline: Instant,
        secrets: &[&str],
        parse: F,
    ) -> Result<Result<T, ClientError>, ClientError>
    where
        F: FnOnce(SiteHttpResponse) -> Result<T, ClientError>,
    {
        let rate_reservation = state
            .limiter
            .acquire_reservation(&request.limits, deadline)
            .await?;
        let site_permit =
            acquire_owned_until(&state.semaphore, deadline, "site concurrency").await?;
        let source_permit = acquire_owned_until(
            &self.inner.per_source[ProviderKind::Site.index()],
            deadline,
            "site provider concurrency",
        )
        .await?;
        let global_permit =
            acquire_owned_until(&self.inner.global, deadline, "global http concurrency").await?;
        let _permits = SitePermits {
            _global: global_permit,
            _source: source_permit,
            _site: site_permit,
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout(
                "site request exceeded its timeout budget before sending".to_owned(),
            ));
        }
        let mut builder = self
            .inner
            .client
            .get(request.url.clone())
            .timeout(remaining);
        if let Some(cookie) = request.cookie {
            builder = builder.header(reqwest::header::COOKIE, cookie);
        }
        if let Some(user_agent) = request.user_agent {
            builder = builder.header(reqwest::header::USER_AGENT, user_agent);
        }
        if let Some(apikey) = request.apikey {
            builder = builder.header("X-API-Key", apikey);
        }
        if let Some(token) = request.token {
            builder = builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in request.extra_headers {
            builder = builder.header(*name, *value);
        }
        // 全部并发许可均已拿到且确认即将真正发出请求，才提交限流时间戳；
        // 此前任意错误/取消都会由 Drop 自动退还配额。
        rate_reservation.commit();
        let response = builder.send().await.map_err(ClientError::from_reqwest)?;
        let status = response.status();
        let final_url = response.url().clone();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let limit = self.inner.max_response_bytes;
        if status.is_success() {
            let body = read_limited(response, limit, deadline).await?;
            let response = SiteHttpResponse {
                status: status.as_u16(),
                final_url,
                content_type,
                body,
            };
            // `_permits` 直到 `parse` 返回后才释放（解析在许可持有期间完成）。
            Ok(parse(response))
        } else {
            let body = read_limited(response, limit, deadline)
                .await
                .unwrap_or_default();
            Err(ClientError::Status {
                status: status.as_u16(),
                message: truncate_for_message(&body, secrets),
            })
        }
    }

    async fn acquire_until(
        &self,
        provider: ProviderKind,
        deadline: Instant,
    ) -> Result<HttpPermits, ClientError> {
        // 先拿按数据源许可，再拿全局许可：被 TMDB 占满的全局许可不会被等待
        // TMDB 源内许可的请求占用，Douban 仍可取得自己的源许可并继续。
        let source_permit = acquire_owned_until(
            &self.inner.per_source[provider.index()],
            deadline,
            &format!("{} http concurrency", provider.as_str()),
        )
        .await?;
        let global_permit =
            acquire_owned_until(&self.inner.global, deadline, "global http concurrency").await?;
        Ok(HttpPermits {
            _global: global_permit,
            _source: Some(source_permit),
        })
    }
}

/// 从原始字符串校验外部 URL（在 `Url::parse` 之前拦截空 `@` userinfo 等被
/// `url` crate 规范化的凭据形式），并返回解析后的 URL。
pub fn validate_external_url_text(raw: &str) -> Result<Url, ClientError> {
    if raw.chars().any(char::is_control) {
        return Err(ClientError::Config(
            "external url must not contain control characters".to_owned(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config(
            "external url must not be empty".to_owned(),
        ));
    }
    let authority = trimmed
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(ClientError::Config(
            "external url must not contain userinfo".to_owned(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|error| ClientError::Config(format!("invalid external url: {error}")))?;
    validate_external_url(&parsed)?;
    Ok(parsed)
}

/// 校验外部不可信 URL：仅允许绝对 `http`/`https`，必须有主机名，禁止 userinfo
/// 与控制字符；允许查询串（部分 Webhook 以查询参数携带 token），但调用方必须
/// 把敏感值纳入 `secrets` 以便错误脱敏。
pub fn validate_external_url(url: &Url) -> Result<(), ClientError> {
    if url.as_str().chars().any(char::is_control) {
        return Err(ClientError::Config(
            "external url must not contain control characters".to_owned(),
        ));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ClientError::Config(
            "external url scheme must be http or https".to_owned(),
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(ClientError::Config(
            "external url must include a host".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ClientError::Config(
            "external url must not contain userinfo".to_owned(),
        ));
    }
    // Url 会把 `http://@host` 这类空 userinfo 规范化掉，这里直接检查 authority。
    let authority = url
        .as_str()
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(ClientError::Config(
            "external url must not contain userinfo".to_owned(),
        ));
    }
    if url.fragment().is_some() {
        return Err(ClientError::Config(
            "external url must not contain a fragment".to_owned(),
        ));
    }
    Ok(())
}

/// 解析外部 URL 的可连接地址。
///
/// 生产模式（`allow_private_network = false`）要求**所有**解析结果均为公网地址，
/// 任一私网/回环/链路本地/云元数据/保留地址即整体拒绝；域名解析包裹 5 秒超时。
/// 返回的 `host` 与 `addrs` 供调用方通过 `resolve_to_addrs` 固定到临时客户端，
/// 杜绝 DNS Rebinding。`allow_private_network = true` 仅供测试夹具使用。
pub async fn resolve_public_addrs(
    url: &Url,
    allow_private_network: bool,
) -> Result<(Option<String>, Vec<SocketAddr>), ClientError> {
    resolve_public_addrs_until(
        url,
        allow_private_network,
        Instant::now() + Duration::from_secs(5),
    )
    .await
}

async fn resolve_public_addrs_until(
    url: &Url,
    allow_private_network: bool,
    deadline: Instant,
) -> Result<(Option<String>, Vec<SocketAddr>), ClientError> {
    validate_external_url(url)?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ClientError::Config("external url has no port".to_owned()))?;
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            if !allow_private_network && !is_public_ipv4(ip) {
                return Err(ClientError::Config(
                    "external url resolves to a non-public address".to_owned(),
                ));
            }
            Ok((None, vec![SocketAddr::new(IpAddr::V4(ip), port)]))
        }
        Some(Host::Ipv6(ip)) => {
            if !allow_private_network && !is_public_ipv6(ip) {
                return Err(ClientError::Config(
                    "external url resolves to a non-public address".to_owned(),
                ));
            }
            Ok((None, vec![SocketAddr::new(IpAddr::V6(ip), port)]))
        }
        Some(Host::Domain(domain)) => {
            if domain.is_empty() {
                return Err(ClientError::Config(
                    "external url host must not be empty".to_owned(),
                ));
            }
            let resolved =
                tokio::time::timeout_at(deadline, tokio::net::lookup_host((domain, port)))
                    .await
                    .map_err(|_| {
                        ClientError::Timeout("external url dns resolution timed out".to_owned())
                    })?
                    .map_err(|error| {
                        ClientError::Http(format!("external url dns resolution failed: {error}"))
                    })?;
            let addrs: Vec<SocketAddr> = resolved.collect();
            if addrs.is_empty() {
                return Err(ClientError::Config(
                    "external url resolved to no addresses".to_owned(),
                ));
            }
            if !allow_private_network && addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
                return Err(ClientError::Config(
                    "external url resolves to a non-public address".to_owned(),
                ));
            }
            Ok((Some(domain.to_owned()), addrs))
        }
        None => Err(ClientError::Config(
            "external url must include a host".to_owned(),
        )),
    }
}

/// 判断 IP 是否属于可公开路由的公网地址（保守拒绝私网、环回、链路本地、CGNAT、
/// 文档/基准/组播/保留段与云元数据地址）。
#[must_use]
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
    {
        return false;
    }
    let octets = ip.octets();
    // 0.0.0.0/8 "this network"
    if octets[0] == 0 {
        return false;
    }
    // 100.64.0.0/10 CGNAT
    if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        return false;
    }
    // 192.88.99.0/24 deprecated 6to4 relay
    if octets[0] == 192 && octets[1] == 88 && octets[2] == 99 {
        return false;
    }
    // 192.0.0.0/24 IETF protocol assignments
    if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 {
        return false;
    }
    // 198.18.0.0/15 benchmarking
    if octets[0] == 198 && (octets[1] & 0xfe) == 18 {
        return false;
    }
    // 240.0.0.0/4 reserved
    if octets[0] >= 240 {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let segments = ip.segments();
    // fc00::/7 unique local
    if (segments[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10 link local
    if (segments[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // 2001:db8::/32 documentation、2001:2::/48 benchmarking、2001:30::/28 ORCHIDv2
    if segments[0] == 0x2001
        && (segments[1] == 0x0db8 || segments[1] == 0x0002 || (segments[1] & 0xfff0) == 0x0030)
    {
        return false;
    }
    // 3fff::/20 documentation (RFC 9637)
    if segments[0] == 0x3fff && (segments[1] & 0xf000) == 0 {
        return false;
    }
    // 2001::/32 Teredo、2001:10::/28 & 2001:20::/28 ORCHID、2002::/16 6to4、
    // 64:ff9b::/96 NAT64 保守拒绝
    if (segments[0] == 0x2001
        && (segments[1] == 0
            || (segments[1] & 0xfff0) == 0x0010
            || (segments[1] & 0xfff0) == 0x0020))
        || segments[0] == 0x2002
        || (segments[0] == 0x0064 && segments[1] == 0xff9b)
    {
        return false;
    }
    // 仅允许 2000::/3 全球单播；其余（含 ::/96、100::/64 等）一律拒绝。
    (segments[0] & 0xe000) == 0x2000
}

fn collect_response_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    const ALLOWED: &[&str] = &["set-cookie", "x-transmission-session-id", "content-type"];
    const MAX_HEADERS: usize = 32;
    const MAX_HEADER_VALUE_BYTES: usize = 8 * 1024;
    let mut collected = Vec::new();
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if !ALLOWED.contains(&lower.as_str()) || collected.len() >= MAX_HEADERS {
            continue;
        }
        let Ok(text) = value.to_str() else {
            continue;
        };
        let truncated: String = text.chars().take(MAX_HEADER_VALUE_BYTES).collect();
        collected.push((lower, truncated));
    }
    collected
}

fn collect_downloader_secrets(request: &DownloaderHttpRequest<'_>) -> Vec<String> {
    let mut secrets: Vec<String> = request
        .secrets
        .iter()
        .filter(|value| !value.trim().is_empty())
        .map(|value| (*value).to_owned())
        .collect();
    for (name, value) in request.headers {
        if (is_sensitive_header(name) || name.eq_ignore_ascii_case("x-transmission-session-id"))
            && !value.trim().is_empty()
        {
            secrets.push((*value).to_owned());
        }
    }
    secrets
}

async fn acquire_owned_until(
    semaphore: &Arc<Semaphore>,
    deadline: Instant,
    what: &str,
) -> Result<OwnedSemaphorePermit, ClientError> {
    match tokio::time::timeout_at(deadline, Arc::clone(semaphore).acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_closed)) => Err(ClientError::Busy(format!("{what} semaphore is closed"))),
        Err(_elapsed) => Err(ClientError::Busy(format!(
            "timed out waiting for {what} semaphore"
        ))),
    }
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cookie"
            | "authorization"
            | "x-api-key"
            | "x-auth-token"
            | "proxy-authorization"
            | "x-emby-token"
            | "x-plex-token"
    )
}

fn collect_media_server_secrets(request: &MediaServerHttpRequest<'_>) -> Vec<String> {
    let mut secrets: Vec<String> = request
        .secrets
        .iter()
        .filter(|value| !value.trim().is_empty())
        .map(|value| (*value).to_owned())
        .collect();
    for (name, value) in request.headers {
        if is_sensitive_header(name) && !value.trim().is_empty() {
            secrets.push((*value).to_owned());
        }
    }
    secrets
}

fn collect_site_secrets(request: &SiteHttpRequest<'_>) -> Vec<String> {
    let mut secrets: Vec<String> = request
        .secrets
        .iter()
        .map(|value| (*value).to_owned())
        .collect();
    for value in [request.cookie, request.apikey, request.token]
        .into_iter()
        .flatten()
    {
        secrets.push(value.to_owned());
    }
    if let Some(token) = request.token {
        secrets.push(format!("Bearer {token}"));
    }
    for (name, value) in request.extra_headers {
        if is_sensitive_header(name) {
            secrets.push((*value).to_owned());
        }
    }
    secrets
}

fn map_external_status(
    label: &str,
    status: u16,
    body: &[u8],
    secrets: &[&str],
) -> Result<Vec<u8>, ClientError> {
    if (200..300).contains(&status) {
        return Ok(body.to_vec());
    }
    let message = truncate_for_message(body, secrets);
    if status == 404 {
        return Err(ClientError::NotFound(format!(
            "{label} returned 404: {message}"
        )));
    }
    Err(ClientError::Status { status, message })
}

async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ClientError> {
    let read = async {
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(ClientError::from_reqwest)? {
            let new_len = body.len().saturating_add(chunk.len());
            if new_len > limit {
                return Err(ClientError::ResponseTooLarge { limit });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    };
    match tokio::time::timeout_at(deadline, read).await {
        Ok(result) => result,
        Err(_) => Err(ClientError::Timeout(
            "http response body read timed out".to_owned(),
        )),
    }
}

/// 读取错误响应体前缀：最多保留前 `limit` 字节，超限时截断保留已读前缀而不是清空，
/// 既防止大错误体放大内存，又保留排障所需的上游错误摘要。
async fn read_prefix_limited(
    mut response: reqwest::Response,
    limit: usize,
    deadline: Instant,
) -> Vec<u8> {
    let read = async {
        let mut body: Vec<u8> = Vec::new();
        while body.len() < limit {
            let Ok(Some(chunk)) = response.chunk().await else {
                break;
            };
            let take = (limit - body.len()).min(chunk.len());
            body.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                break;
            }
        }
        body
    };
    tokio::time::timeout_at(deadline, read)
        .await
        .unwrap_or_default()
}

/// 错误响应体摘要：先把进入脱敏的 body 限定在 UTF-8 安全的有界窗口（最多前
/// [`MAX_REDACT_WINDOW_BYTES`] 字节），在窗口上完成精确凭据脱敏与通用参数脱敏，
/// 最后才截断到 [`MAX_ERROR_MESSAGE_CHARS`] 个字符。
///
/// 顺序很重要：若先截断，跨过 256 字符边界的 cookie / apikey 只会剩下前缀，后续的
/// 精确脱敏便无法匹配完整 secret，导致凭据前缀残留在错误信息里；而先取 64 KiB
/// 窗口既保留该不变式（窗口远大于 256 字符），又杜绝 4 MiB 响应体在摘要路径上的
/// 内存与 CPU 放大。
fn truncate_for_message(body: &[u8], secrets: &[&str]) -> String {
    // 先零分配按 UTF-8 字符跳过全部前导 Unicode 空白（含 VT/NBSP/全角空格），
    // 避免任何空白把完整凭据挤出窗口；后续只做 trim_end，绝不再裁掉开头，
    // 否则被窗口截断的 secret 会以“前缀”形式残留。
    let body = &body[skip_leading_unicode_whitespace(body)..];
    let max_secret = secrets.iter().map(|secret| secret.len()).max().unwrap_or(0);
    let window_limit = MAX_REDACT_WINDOW_BYTES.saturating_add(max_secret);
    let window = bounded_utf8_prefix(body, window_limit);
    let text = String::from_utf8_lossy(window);
    let trimmed = text.trim_end();
    let exact = redact_exact_secrets(trimmed, secrets);
    let redacted = redact_secrets_in_text(&exact);
    let mut message: String = redacted.chars().take(MAX_ERROR_MESSAGE_CHARS).collect();
    if redacted.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        message.push('…');
    }
    message
}

/// 跳过前导 Unicode `White_Space`，返回首个非空白字节偏移。
///
/// 逐字符解码合法 UTF-8；遇到非空白字符或非法 UTF-8 立即停止，全程零分配。
fn skip_leading_unicode_whitespace(body: &[u8]) -> usize {
    let mut index = 0;
    while index < body.len() {
        let first = body[index];
        let width = match first {
            0x00..=0x7F => 1,
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => break,
        };
        let Some(end) = index.checked_add(width) else {
            break;
        };
        let Some(slice) = body.get(index..end) else {
            break;
        };
        let Ok(decoded) = std::str::from_utf8(slice) else {
            break;
        };
        let Some(ch) = decoded.chars().next() else {
            break;
        };
        if !ch.is_whitespace() {
            break;
        }
        index = end;
    }
    index
}

/// 返回 `body` 中不超过 `limit` 字节的最长 UTF-8 合法前缀。
fn bounded_utf8_prefix(body: &[u8], limit: usize) -> &[u8] {
    if body.len() <= limit {
        return body;
    }
    let mut end = limit;
    while end > 0 && (body[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    &body[..end]
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{
        MAX_REDACT_WINDOW_BYTES, bounded_utf8_prefix, redirect_allowed, truncate_for_message,
        validate_base_url,
    };

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("test url parses")
    }

    #[test]
    fn redirect_allowed_only_same_origin_or_standard_upgrade() {
        // 同源（同 scheme / host / port）允许。
        assert!(redirect_allowed(
            &url("https://api.example.com/a"),
            &url("https://api.example.com/b")
        ));
        assert!(redirect_allowed(
            &url("https://api.example.com:443/a"),
            &url("https://api.example.com/b")
        ));
        assert!(redirect_allowed(
            &url("http://api.example.com/a"),
            &url("http://api.example.com/b")
        ));
        // 唯一允许的 scheme 变化：http:80 → https:443。
        assert!(redirect_allowed(
            &url("http://api.example.com/a"),
            &url("https://api.example.com/b")
        ));
        assert!(redirect_allowed(
            &url("http://api.example.com:80/a"),
            &url("https://api.example.com:443/b")
        ));
        // 同 host 不同端口必须拒绝。
        assert!(!redirect_allowed(
            &url("https://api.example.com/a"),
            &url("https://api.example.com:8443/b")
        ));
        assert!(!redirect_allowed(
            &url("http://api.example.com:8080/a"),
            &url("http://api.example.com/b")
        ));
        // 非标准 http 端口不能升级到 https（即便端口相同）。
        assert!(!redirect_allowed(
            &url("http://api.example.com:8080/a"),
            &url("https://api.example.com/b")
        ));
        assert!(!redirect_allowed(
            &url("http://api.example.com:8080/a"),
            &url("https://api.example.com:8080/b")
        ));
        assert!(!redirect_allowed(
            &url("http://api.example.com/a"),
            &url("https://api.example.com:8443/b")
        ));
        // HTTPS → HTTP 降级拒绝。
        assert!(!redirect_allowed(
            &url("https://api.example.com/a"),
            &url("http://api.example.com/b")
        ));
        // 跨 host 拒绝。
        assert!(!redirect_allowed(
            &url("https://api.example.com/a"),
            &url("https://evil.example.com/b")
        ));
        assert!(!redirect_allowed(
            &url("https://api.example.com/a"),
            &url("http://evil.example.com/b")
        ));
    }

    #[test]
    fn validate_base_url_accepts_http_and_https_with_paths() {
        assert!(validate_base_url("https://api.themoviedb.org/3").is_ok());
        assert!(validate_base_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_base_url("https://example.com/api/v2/").is_ok());
        assert!(validate_base_url("  https://example.com  ").is_ok());
    }

    #[test]
    fn validate_base_url_rejects_dangerous_forms() {
        for invalid in [
            "",
            "api.themoviedb.org/3",
            "/relative/path",
            "ftp://example.com/3",
            "file:///etc/passwd",
            "http://",
            "https://user:pw@example.com/3",
            "https://user@example.com/3",
            "http://@example.com/3",
            "https://example.com/3?api_key=SECRET",
            "https://example.com/3#fragment",
            "https://example.com/3?",
            "https://example.com/3#",
        ] {
            let result = validate_base_url(invalid);
            assert!(
                result.is_err(),
                "expected base_url to be rejected: {invalid:?}"
            );
        }
    }
    #[test]
    fn truncate_for_message_skips_leading_whitespace_before_window_and_redacts() {
        let secret = "A1B2C3D4E5F60718293A4B5C6D7E8F90";
        let body = format!("{}{secret}", " ".repeat(MAX_REDACT_WINDOW_BYTES - 31));
        let message = truncate_for_message(body.as_bytes(), &[secret]);
        assert!(
            !message.contains("A1B2C3D4E5F60718293A4B5C6D7E8F90"),
            "secret prefix leaked: {message}"
        );
        assert!(
            !message.contains("A1B2C3D4E5F60718293A4B5C6D7E8F"),
            "secret partial leaked: {message}"
        );
        assert!(
            message.contains("[REDACTED]"),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn truncate_for_message_skips_unicode_whitespace_variants_before_window() {
        let secret = "A1B2C3D4E5F60718293A4B5C6D7E8F90";
        for pad in ["\u{000B}", "\u{00A0}", "\u{3000}"] {
            let fill = pad.repeat(MAX_REDACT_WINDOW_BYTES);
            let body = format!("{fill}{secret}");
            let message = truncate_for_message(body.as_bytes(), &[secret]);
            for needle in [
                secret,
                "A1B2C3D4E5F60718293A4B5C6D7E8F",
                "A1B2C3D4E5F60718293A4B5C6D7E8",
            ] {
                assert!(
                    !message.contains(needle),
                    "secret leaked for pad {pad:?}: {message}"
                );
            }
            assert!(
                message.contains("[REDACTED]"),
                "unexpected message for pad {pad:?}: {message}"
            );
            assert!(message.chars().count() <= 257);
        }
    }

    #[test]
    fn truncate_for_message_redacts_boundary_secrets_before_truncating() {
        let secret = "BOUNDARY-SECRET-0123456789";
        let mut body = "x".repeat(240);
        body.push_str(secret);
        body.push_str(" tail");
        let message = truncate_for_message(body.as_bytes(), &[secret]);
        assert!(
            !message.contains("BOUNDARY"),
            "secret prefix leaked: {message}"
        );
        assert!(message.contains(omni_core::REDACTED));
        assert!(message.chars().count() <= 257);
    }

    #[test]
    fn truncate_for_message_bounds_four_mib_token_body() {
        let body = "token=a ".repeat((4 * 1024 * 1024) / 8);
        let started = std::time::Instant::now();
        let message = truncate_for_message(body.as_bytes(), &[]);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "4 MiB error body truncation took too long: {elapsed:?}"
        );
        assert!(!message.contains("token=a"), "token parameter value leaked");
        assert!(message.contains(omni_core::REDACTED));
    }

    #[test]
    fn truncate_for_message_does_not_redact_numeric_ones_or_amplify() {
        let body = "1".repeat(4 * 1024 * 1024);
        let started = std::time::Instant::now();
        let message = truncate_for_message(body.as_bytes(), &["1"]);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "numeric error body truncation took too long: {elapsed:?}"
        );
        assert!(
            !message.contains(omni_core::REDACTED),
            "digit 1 was over-redacted"
        );
        assert!(message.starts_with("1111"));
        assert_eq!(message.chars().count(), 257);
    }

    #[test]
    fn truncate_for_message_handles_utf8_boundary_window() {
        let body = "中".repeat(MAX_REDACT_WINDOW_BYTES);
        let prefix = bounded_utf8_prefix(body.as_bytes(), MAX_REDACT_WINDOW_BYTES);
        assert!(std::str::from_utf8(prefix).is_ok());
        assert!(prefix.len() <= MAX_REDACT_WINDOW_BYTES);
        let message = truncate_for_message(body.as_bytes(), &[]);
        assert!(message.chars().count() <= 257);
        assert!(message.starts_with('中'));
    }
}
