use axum::Json;
use axum::http::header::{RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use mp_core::{ApiResponse, ValidationIssue};
use serde_json::{Value, json};

/// HTTP API 统一错误响应，输出 `ApiResponse` 壳并保留状态码与认证挑战头。
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    www_authenticate: bool,
    mfa_required: bool,
    retry_after: Option<u64>,
    data: Option<Value>,
}

impl ApiError {
    /// 构造 400 参数或业务错误。
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    /// 构造 401 未认证错误，并附带 `WWW-Authenticate: Bearer`。
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            www_authenticate: true,
            ..Self::new(StatusCode::UNAUTHORIZED, message)
        }
    }

    /// 构造 403 权限不足错误。
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    /// 构造 404 资源不存在错误。
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// 构造 409 冲突错误。
    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// 构造 422 校验错误：顶层消息固定为“请求参数不正确”，`data` 为
    /// 非空 `ValidationIssue[]`。
    #[must_use]
    pub fn validation(
        location: Vec<Value>,
        message: impl Into<String>,
        error_type: impl Into<String>,
    ) -> Self {
        let issue = ValidationIssue {
            location,
            message: message.into(),
            error_type: error_type.into(),
        };
        Self {
            data: Some(json!([issue])),
            ..Self::new(StatusCode::UNPROCESSABLE_ENTITY, "请求参数不正确")
        }
    }

    /// 构造 429 限流错误，并附带 `Retry-After` 秒数。
    #[must_use]
    pub fn too_many_requests(retry_after: u64) -> Self {
        Self {
            retry_after: Some(retry_after),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "登录失败次数过多，请稍后再试",
            )
        }
    }

    /// 构造自定义消息的 429 限流错误，并附带 `Retry-After` 秒数。
    #[must_use]
    pub fn rate_limited(retry_after: u64, message: impl Into<String>) -> Self {
        Self {
            retry_after: Some(retry_after),
            ..Self::new(StatusCode::TOO_MANY_REQUESTS, message)
        }
    }

    /// 构造 501 尚未实现错误。
    #[must_use]
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, message)
    }

    /// 构造 502 上游媒体服务错误。
    #[must_use]
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, message)
    }

    /// 构造 503 服务暂不可用错误。
    #[must_use]
    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    /// 构造 500 内部错误并记录诊断信息。
    #[must_use]
    pub fn internal(error: impl std::fmt::Display) -> Self {
        eprintln!("internal server error: {error}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "内部服务错误")
    }

    /// 构造 401 二次验证挑战响应，附带 `X-MFA-Required: true`。
    #[must_use]
    pub fn mfa_required() -> Self {
        Self {
            mfa_required: true,
            data: Some(json!({"mfa_methods": ["otp"]})),
            ..Self::unauthorized("需要二次验证")
        }
    }

    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            www_authenticate: false,
            mfa_required: false,
            retry_after: None,
            data: None,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ApiResponse::<Value> {
            success: false,
            message: self.message,
            data: self.data,
        };
        let mut response = (self.status, Json(body)).into_response();
        if self.www_authenticate {
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if self.mfa_required {
            response
                .headers_mut()
                .insert("x-mfa-required", HeaderValue::from_static("true"));
        }
        if let Some(retry_after) = self.retry_after {
            if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                response.headers_mut().insert(RETRY_AFTER, value);
            }
        }
        response
    }
}
