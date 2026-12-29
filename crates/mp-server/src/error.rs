use axum::Json;
use axum::http::header::WWW_AUTHENTICATE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use mp_core::ApiResponse;
use serde_json::Value;

/// HTTP API 统一错误响应，输出 `ApiResponse` 壳并保留状态码与认证挑战头。
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
    www_authenticate: bool,
    mfa_required: bool,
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

    /// 构造 422 请求参数校验错误。
    #[must_use]
    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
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
            data: Some(serde_json::json!({"mfa_methods": ["otp"]})),
            ..Self::unauthorized("需要二次验证")
        }
    }

    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            www_authenticate: false,
            mfa_required: false,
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
        response
    }
}
