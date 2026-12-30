//! Subsonic 协议错误类型。
//!
//! 除登录限流与并发繁忙使用 HTTP 429 外，所有协议错误都以 HTTP 200 +
//! `status:"failed"` 信封返回；消息只使用固定安全文本，绝不回显路径、SQL 或密钥。

use axum::http::StatusCode;

/// 协议层错误：错误码、稳定消息与可选的重试秒数。
#[derive(Debug, Clone)]
pub(crate) struct ApiError {
    /// Subsonic 错误码（0/10/40/70）。
    pub(crate) code: i64,
    /// 面向客户端的稳定消息（不含敏感信息）。
    pub(crate) message: String,
    /// HTTP 状态码（协议错误为 200，限流/繁忙为 429）。
    pub(crate) status: StatusCode,
    /// `Retry-After` 秒数（仅 429）。
    pub(crate) retry_after: Option<u64>,
}

impl ApiError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            status: StatusCode::OK,
            retry_after: None,
        }
    }

    /// 参数缺失、重复、越界或格式非法（错误码 10）。
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(10, message)
    }

    /// 必填参数缺失（错误码 10）。
    pub(crate) fn missing(parameter: &str) -> Self {
        Self::invalid(format!("Required parameter is missing: {parameter}"))
    }

    /// 认证失败（错误码 40）。
    pub(crate) fn wrong_credentials() -> Self {
        Self::new(40, "Wrong username or password")
    }

    /// 资源不存在或不可见（错误码 70）。
    pub(crate) fn not_found() -> Self {
        Self::new(70, "Requested data was not found")
    }

    /// 内部错误（错误码 0，绝不回显细节）。
    pub(crate) fn internal() -> Self {
        Self::new(0, "Internal server error")
    }

    /// 并发信号量已满（HTTP 429，错误码 0）。
    pub(crate) fn busy() -> Self {
        Self {
            code: 0,
            message: "Server busy".to_owned(),
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some(1),
        }
    }

    /// 登录失败限流（HTTP 429，错误码 0）。
    pub(crate) fn rate_limited(retry_after: u64) -> Self {
        Self {
            code: 0,
            message: "Too many login attempts".to_owned(),
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some(retry_after),
        }
    }
}
