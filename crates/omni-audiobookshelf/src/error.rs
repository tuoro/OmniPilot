//! Audiobookshelf 协议层统一错误类型。
//!
//! 对外只输出稳定的通用摘要（`{"error": "..."}`），绝不回显路径、SQL、token 或
//! 其它内部细节；内部错误也不把原始错误文本写入日志。

use axum::Json;
use axum::http::header;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use omni_emby::EmbyError;
use omni_storage::StorageError;
use serde_json::json;
use thiserror::Error;

/// Audiobookshelf 协议层错误（映射为通用 HTTP 响应）。
#[derive(Debug, Error)]
pub(crate) enum AbsError {
    /// 资源不存在（也用于未启用的根目录、非有声书条目、越界文件等）。
    #[error("not found")]
    NotFound,
    /// 未认证或令牌已失效。
    #[error("unauthorized")]
    Unauthorized,
    /// 请求参数或 JSON 请求体不合法。
    #[error("bad request")]
    BadRequest,
    /// JSON 请求体超过大小上限。
    #[error("payload too large")]
    PayloadTooLarge,
    /// 登录失败限流（附带建议重试秒数）。
    #[error("rate limited")]
    RateLimited(u64),
    /// 文件读取/直连流并发已满。
    #[error("busy")]
    Busy,
    /// 持久化层错误（不向客户端回显细节）。
    #[error("storage error")]
    Storage(#[from] StorageError),
    /// 内部错误（仅用于控制流，不向客户端回显细节）。
    #[error("internal error: {0}")]
    Internal(String),
}

impl IntoResponse for AbsError {
    fn into_response(self) -> Response {
        let (status, message, retry_after) = match &self {
            Self::NotFound => (StatusCode::NOT_FOUND, "Not Found", None),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "Unauthorized", None),
            Self::BadRequest => (StatusCode::BAD_REQUEST, "Bad Request", None),
            Self::PayloadTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large", None),
            Self::RateLimited(seconds) => (
                StatusCode::TOO_MANY_REQUESTS,
                "Too Many Requests",
                Some(*seconds),
            ),
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, "Too Many Requests", None),
            Self::Storage(_) | Self::Internal(_) => {
                // 绝不记录原始错误文本：其中可能带有路径或外部输入。
                tracing::warn!("audiobookshelf request failed with an internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                    None,
                )
            }
        };
        let mut response = (status, Json(json!({"error": message}))).into_response();
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if status == StatusCode::UNAUTHORIZED {
            headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if let Some(seconds) = retry_after {
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                headers.insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

impl From<EmbyError> for AbsError {
    fn from(error: EmbyError) -> Self {
        match error {
            EmbyError::NotFound
            | EmbyError::Forbidden
            | EmbyError::BadRequest
            | EmbyError::Unauthorized => Self::NotFound,
            EmbyError::RateLimited(_) | EmbyError::Busy => Self::Busy,
            EmbyError::Storage(error) => Self::Storage(error),
            EmbyError::ScanInProgress | EmbyError::Io(_) | EmbyError::Internal(_) => {
                Self::Internal("contained file operation failed".to_owned())
            }
        }
    }
}
