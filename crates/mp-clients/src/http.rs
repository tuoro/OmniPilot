use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

use crate::error::ClientError;
use crate::redact::redact_secrets_in_text;

/// 单个响应体允许的最大字节数（4 MiB）。
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 默认全局并发上限。
pub const DEFAULT_GLOBAL_CONCURRENCY: usize = 16;
/// 默认单数据源并发上限。
pub const DEFAULT_PER_SOURCE_CONCURRENCY: usize = 8;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_MESSAGE_CHARS: usize = 256;
const MAX_IDLE_CONNECTIONS_PER_HOST: usize = 8;
const MAX_REDIRECTS: usize = 5;

/// 已知的媒体数据源（用于固定大小的并发信号量映射，禁止任意字符串增长）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    /// TMDB。
    Tmdb,
    /// 豆瓣。
    Douban,
}

impl ProviderKind {
    /// 日志/错误信息中使用的固定名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Douban => "douban",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Tmdb => 0,
            Self::Douban => 1,
        }
    }
}

/// 校验 `base_url`：必须是绝对 `http`/`https` URL，带主机名，且不含 userinfo、
/// query 或 fragment。失败时返回 [`ClientError::Config`]，错误信息不回显原始 URL。
pub fn validate_base_url(raw: &str) -> Result<(), ClientError> {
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

/// 重定向目标是否允许：仅同主机、且禁止 HTTPS → HTTP 降级（HTTP → HTTPS 升级允许）。
pub(crate) fn redirect_allowed(previous: &Url, next: &Url) -> bool {
    let same_host = match (previous.host_str(), next.host_str()) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => false,
    };
    if !same_host {
        return false;
    }
    if previous.scheme() == "https" && next.scheme() == "http" {
        return false;
    }
    matches!(next.scheme(), "http" | "https")
}

/// 共享的 HTTP 传输层。
///
/// 内部复用同一个 `reqwest::Client`（rustls、gzip、brotli、连接池、连接/请求
/// 超时、仅同主机且不降级的重定向），并在每次网络请求外层同时受按数据源
/// 信号量与全局信号量约束（先取按数据源许可，再取全局许可，避免一个数据源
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
    per_source: [Arc<Semaphore>; 2],
    max_response_bytes: usize,
}

/// 一次请求持有的许可；字段按声明顺序析构（先还全局、再还按数据源）。
struct HttpPermits {
    _global: OwnedSemaphorePermit,
    _source: OwnedSemaphorePermit,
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
                ],
                max_response_bytes: MAX_RESPONSE_BYTES,
            }),
        })
    }

    /// GET 请求并返回 JSON（响应体大小受 4 MiB 上限约束）。
    pub async fn get_json(
        &self,
        provider: ProviderKind,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let bytes = self.get_bytes(provider, url, headers, timeout).await?;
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
    ) -> Result<Vec<u8>, ClientError> {
        let _permits = self.acquire(provider).await?;
        let mut request = self.inner.client.get(url.clone()).timeout(timeout);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.map_err(ClientError::from_reqwest)?;
        let status = response.status();
        let limit = self.inner.max_response_bytes;

        if status.is_success() {
            if let Some(length) = response.content_length() {
                if length > limit as u64 {
                    return Err(ClientError::ResponseTooLarge { limit });
                }
            }
            read_limited(response, limit).await
        } else {
            let body = read_limited(response, limit).await.unwrap_or_default();
            let message = truncate_for_message(&body);
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(ClientError::NotFound(format!(
                    "{} returned 404: {message}",
                    provider.as_str()
                )));
            }
            Err(ClientError::Status {
                status: status.as_u16(),
                message,
            })
        }
    }

    async fn acquire(&self, provider: ProviderKind) -> Result<HttpPermits, ClientError> {
        // 先拿按数据源许可，再拿全局许可：被 TMDB 占满的全局许可不会被等待
        // TMDB 源内许可的请求占用，Douban 仍可取得自己的源许可并继续。
        let source_semaphore = Arc::clone(&self.inner.per_source[provider.index()]);
        let source_permit = source_semaphore.acquire_owned().await.map_err(|_| {
            ClientError::Busy(format!(
                "http semaphore for {} is closed",
                provider.as_str()
            ))
        })?;
        let global_permit = Arc::clone(&self.inner.global)
            .acquire_owned()
            .await
            .map_err(|_| ClientError::Busy("global http semaphore is closed".to_owned()))?;
        Ok(HttpPermits {
            _global: global_permit,
            _source: source_permit,
        })
    }
}

async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ClientError> {
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(ClientError::from_reqwest)? {
        let new_len = body.len().saturating_add(chunk.len());
        if new_len > limit {
            return Err(ClientError::ResponseTooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn truncate_for_message(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let mut message: String = trimmed.chars().take(MAX_ERROR_MESSAGE_CHARS).collect();
    if trimmed.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        message.push('…');
    }
    redact_secrets_in_text(&message)
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{redirect_allowed, validate_base_url};

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("test url parses")
    }

    #[test]
    fn redirect_allowed_only_same_host_without_downgrade() {
        assert!(redirect_allowed(
            &url("https://api.example.com/a"),
            &url("https://api.example.com/b")
        ));
        assert!(redirect_allowed(
            &url("http://api.example.com/a"),
            &url("https://api.example.com/b")
        ));
        assert!(redirect_allowed(
            &url("https://api.example.com/a"),
            &url("https://api.example.com:8443/b")
        ));
        assert!(!redirect_allowed(
            &url("https://api.example.com/a"),
            &url("http://api.example.com/b")
        ));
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
}
