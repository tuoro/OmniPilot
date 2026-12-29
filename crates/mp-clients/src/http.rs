use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

use crate::error::ClientError;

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

/// 共享的 HTTP 传输层。
///
/// 内部复用同一个 `reqwest::Client`（rustls、gzip、brotli、连接池、连接/请求
/// 超时），并在每次网络请求外层同时受全局信号量与按数据源信号量约束。
/// 响应体以流式分块读取：`Content-Length` 超限立即拒绝，累计超过
/// [`MAX_RESPONSE_BYTES`] 时中止并返回 [`ClientError::ResponseTooLarge`]，
/// 不会无界缓冲。
#[derive(Clone)]
pub struct HttpClient {
    inner: Arc<HttpClientInner>,
}

struct HttpClientInner {
    client: Client,
    global: Arc<Semaphore>,
    per_source: Mutex<HashMap<String, Arc<Semaphore>>>,
    per_source_limit: usize,
    max_response_bytes: usize,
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
            .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
            .gzip(true)
            .brotli(true)
            .build()
            .map_err(ClientError::from_reqwest)?;
        Ok(Self {
            inner: Arc::new(HttpClientInner {
                client,
                global: Arc::new(Semaphore::new(global_concurrency.max(1))),
                per_source: Mutex::new(HashMap::new()),
                per_source_limit: per_source_concurrency.max(1),
                max_response_bytes: MAX_RESPONSE_BYTES,
            }),
        })
    }

    /// GET 请求并返回 JSON（响应体大小受 4 MiB 上限约束）。
    pub async fn get_json(
        &self,
        source: &str,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let bytes = self.get_bytes(source, url, headers, timeout).await?;
        serde_json::from_slice(&bytes).map_err(|error| {
            ClientError::InvalidResponse(format!("{source} returned invalid json: {error}"))
        })
    }

    /// GET 请求并返回原始响应体（响应体大小受 4 MiB 上限约束）。
    pub async fn get_bytes(
        &self,
        source: &str,
        url: &Url,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Vec<u8>, ClientError> {
        let _permits = self.acquire(source).await?;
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
                    "{source} returned 404: {message}"
                )));
            }
            Err(ClientError::Status {
                status: status.as_u16(),
                message,
            })
        }
    }

    async fn acquire(
        &self,
        source: &str,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), ClientError> {
        let global = Arc::clone(&self.inner.global)
            .acquire_owned()
            .await
            .map_err(|_| ClientError::Busy("global http semaphore is closed".to_owned()))?;
        let source_semaphore = {
            let mut per_source = self
                .inner
                .per_source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                per_source
                    .entry(source.to_owned())
                    .or_insert_with(|| Arc::new(Semaphore::new(self.inner.per_source_limit))),
            )
        };
        let source_permit = source_semaphore
            .acquire_owned()
            .await
            .map_err(|_| ClientError::Busy(format!("http semaphore for {source} is closed")))?;
        Ok((global, source_permit))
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
    message
}
