use thiserror::Error;

/// 外部服务客户端统一错误类型。
///
/// 所有变体均可克隆（`reqwest::Error` 在构造时已转为字符串），因此可以在
/// `SingleFlight` 的多个等待者之间共享同一个错误。
#[derive(Debug, Clone, Error)]
pub enum ClientError {
    /// 网络或协议层错误（连接失败、非超时的传输错误等）。
    #[error("http request failed: {0}")]
    Http(String),
    /// 请求超时。
    #[error("http request timed out: {0}")]
    Timeout(String),
    /// 响应体超过字节上限。
    #[error("response body exceeds the {limit} byte limit")]
    ResponseTooLarge {
        /// 允许的最大字节数。
        limit: usize,
    },
    /// 下载器快照聚合超过安全上限（文件总数/路径字节/单种子文件数）。
    #[error("downloader snapshot exceeds safety limit: {limit}")]
    SnapshotLimit {
        /// 被触发的上限名称。
        limit: &'static str,
    },
    /// 客户端或数据源配置不合法。
    #[error("invalid client configuration: {0}")]
    Config(String),
    /// 数据源返回了无法解析的响应。
    #[error("invalid response from provider: {0}")]
    InvalidResponse(String),
    /// 数据源返回非 2xx 状态码（404 单独映射为 [`ClientError::NotFound`]）。
    #[error("provider returned HTTP {status}: {message}")]
    Status {
        /// HTTP 状态码。
        status: u16,
        /// 截断后的响应摘要。
        message: String,
    },
    /// 下载器登录被拒绝（账号密码错误、来源 IP 被封禁或认证未通过）。
    #[error("login rejected: {0}")]
    AuthRejected(String),
    /// 数据源返回 404 或资源不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 数据源熔断器处于打开状态。
    #[error("circuit breaker is open for provider: {0}")]
    CircuitOpen(String),
    /// 并发限制器不可用。
    #[error("concurrency limiter is unavailable: {0}")]
    Busy(String),
    /// 站点本地限流器在请求超时预算内无法获得许可。
    #[error("rate limited; retry after {retry_after_ms} ms")]
    RateLimited {
        /// 距离下一次可用许可的等待毫秒数。
        retry_after_ms: u64,
    },
    /// 没有可用的媒体数据源（未配置或已禁用）。
    #[error("no media provider is configured")]
    NoProvider,
    /// 所有已尝试的数据源都失败。
    #[error("all media providers failed: {0}")]
    ProvidersFailed(String),
    /// 本地识别失败。
    #[error("media recognition failed: {0}")]
    Recognition(String),
    /// 序列化或反序列化缓存负载失败。
    #[error("serialization failed: {0}")]
    Serialization(String),
    /// 缓存读写失败（调用方通常会降级处理）。
    #[error("cache error: {0}")]
    Cache(String),
}

impl ClientError {
    /// 将 `reqwest::Error` 转为可克隆的错误（超时单独归类）。
    ///
    /// 使用 `without_url()` 去掉 URL（其中可能包含 `api_key` 查询参数），并对
    /// 文本再做一次凭据参数脱敏。
    pub(crate) fn from_reqwest(error: reqwest::Error) -> Self {
        let error = error.without_url();
        let message = crate::redact::redact_secrets_in_text(&error.to_string());
        if error.is_timeout() {
            Self::Timeout(message)
        } else {
            Self::Http(message)
        }
    }

    /// 对错误文本中实际配置的凭据（原始值与 URL 编码形式）做精确脱敏。
    #[must_use]
    pub fn redact_secrets(self, secrets: &[&str]) -> Self {
        let redact = |text: String| crate::redact::redact_exact_secrets(&text, secrets);
        match self {
            Self::Http(message) => Self::Http(redact(message)),
            Self::Timeout(message) => Self::Timeout(redact(message)),
            Self::ResponseTooLarge { limit } => Self::ResponseTooLarge { limit },
            Self::SnapshotLimit { limit } => Self::SnapshotLimit { limit },
            Self::Config(message) => Self::Config(redact(message)),
            Self::InvalidResponse(message) => Self::InvalidResponse(redact(message)),
            Self::Status { status, message } => Self::Status {
                status,
                message: redact(message),
            },
            Self::AuthRejected(message) => Self::AuthRejected(redact(message)),
            Self::NotFound(message) => Self::NotFound(redact(message)),
            Self::CircuitOpen(message) => Self::CircuitOpen(redact(message)),
            Self::Busy(message) => Self::Busy(redact(message)),
            Self::RateLimited { retry_after_ms } => Self::RateLimited { retry_after_ms },
            Self::NoProvider => Self::NoProvider,
            Self::ProvidersFailed(message) => Self::ProvidersFailed(redact(message)),
            Self::Recognition(message) => Self::Recognition(redact(message)),
            Self::Serialization(message) => Self::Serialization(redact(message)),
            Self::Cache(message) => Self::Cache(redact(message)),
        }
    }

    /// 是否属于应计入数据源熔断失败的错误。
    ///
    /// 只有网络层错误、5xx、响应超限与非法响应计入失败；4xx 业务未命中
    /// （包括 404）、本地配置/并发错误与本地限流等待（[`ClientError::RateLimited`]）
    /// 都视为数据源健康。
    #[must_use]
    pub fn counts_as_provider_failure(&self) -> bool {
        match self {
            Self::Http(_) | Self::Timeout(_) | Self::ResponseTooLarge { .. } => true,
            Self::SnapshotLimit { .. } => true,
            Self::InvalidResponse(_) => true,
            Self::Status { status, .. } => *status >= 500,
            _ => false,
        }
    }

    /// 是否为“未找到”（404 / [`ClientError::NotFound`]）。
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_)) || matches!(self, Self::Status { status: 404, .. })
    }
}
