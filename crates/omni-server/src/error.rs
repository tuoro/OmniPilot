//! Route A 统一错误响应：标准 HTTP 状态码 + `{code,message,details?}` JSON。

use std::fmt;

use axum::Json;
use axum::http::header::{RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 单个校验问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    /// 出错位置，例如 `["body", "name"]`。
    pub location: Vec<String>,
    /// 人类可读说明。
    pub message: String,
    /// 机器可读错误类型。
    pub error_type: String,
}

/// 统一错误结构。
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    details: Option<Vec<ValidationIssue>>,
    headers: Vec<(HeaderName, HeaderValue)>,
    mfa_required: bool,
    retry_after: Option<u64>,
}

impl ApiError {
    /// 构造任意状态码的错误。
    #[must_use]
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
            headers: Vec::new(),
            mfa_required: false,
            retry_after: None,
        }
    }

    /// 422 校验错误。
    #[must_use]
    pub fn validation(
        location: Vec<String>,
        message: impl Into<String>,
        error_type: &'static str,
    ) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: "validation_error",
            message: "请求参数不正确".to_owned(),
            details: Some(vec![ValidationIssue {
                location,
                message: message.into(),
                error_type: error_type.to_owned(),
            }]),
            headers: Vec::new(),
            mfa_required: false,
            retry_after: None,
        }
    }

    /// 单字段校验错误。
    #[must_use]
    pub fn field(
        location: &str,
        field: &str,
        message: impl Into<String>,
        error_type: &'static str,
    ) -> Self {
        Self::validation(
            vec![location.to_owned(), field.to_owned()],
            message,
            error_type,
        )
    }

    /// 401 未认证。
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    /// 403 权限不足。
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    /// 404 资源不存在。
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// 409 冲突。
    #[must_use]
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// 429 限流；可携带 `Retry-After` 秒数。
    #[must_use]
    pub fn rate_limited(message: impl Into<String>, retry_after: Option<u64>) -> Self {
        Self {
            retry_after,
            ..Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
        }
    }

    /// 400 请求错误。
    #[must_use]
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    /// 503 服务不可用。
    #[must_use]
    pub fn service_unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
    }

    /// 502 上游错误（仅安全摘要，不泄露上游原文）。
    #[must_use]
    pub fn bad_gateway(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, code, message)
    }

    /// 500 内部错误；对外只返回稳定安全摘要。
    #[must_use]
    pub fn internal<E: fmt::Display>(_error: E) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "服务器内部错误",
        )
    }

    /// 标记需要 MFA（保留兼容响应头）。
    #[must_use]
    pub fn with_mfa_required(mut self) -> Self {
        self.mfa_required = true;
        self
    }

    /// 追加响应头。
    #[must_use]
    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    /// 返回状态码。
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    /// 返回机器错误码。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// 返回消息。
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = serde_json::Map::new();
        body.insert("code".to_owned(), Value::String(self.code.to_owned()));
        body.insert("message".to_owned(), Value::String(self.message));
        if let Some(details) = self.details {
            if let Ok(value) = serde_json::to_value(details) {
                body.insert("details".to_owned(), value);
            }
        }
        let mut response = (self.status, Json(Value::Object(body))).into_response();
        let headers = response.headers_mut();
        for (name, value) in self.headers {
            headers.insert(name, value);
        }
        if self.status == StatusCode::UNAUTHORIZED {
            headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if self.mfa_required {
            headers.insert("x-mfa-required", HeaderValue::from_static("true"));
        }
        if let Some(retry_after) = self.retry_after {
            if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                headers.insert(RETRY_AFTER, value);
            }
        }
        response
    }
}

/// Axum fallback：未知路由返回同构 404 JSON。
pub(crate) async fn route_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "route_not_found", "资源不存在")
}

/// Axum method-not-allowed fallback：返回同构 405 JSON。
pub(crate) async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "请求方法不被允许",
    )
}

#[cfg(test)]
mod tests {
    use super::ApiError;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    async fn body_json(error: ApiError) -> (StatusCode, serde_json::Value) {
        let response = error.into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body collects");
        let value = serde_json::from_slice(&bytes).expect("json body");
        (status, value)
    }

    #[tokio::test]
    async fn validation_errors_use_standard_structure() {
        let (status, value) = body_json(ApiError::validation(
            vec!["body".to_owned(), "password".to_owned()],
            "password过短",
            "value_error",
        ))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(value["code"], "validation_error");
        assert_eq!(value["message"], "请求参数不正确");
        assert_eq!(value["details"][0]["location"][1], "password");
        assert!(value.get("success").is_none());
        assert!(value.get("data").is_none());
    }

    #[tokio::test]
    async fn unauthorized_and_forbidden_have_no_details() {
        let (status, value) = body_json(ApiError::unauthorized("未认证")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(value["code"], "unauthorized");
        assert!(value.get("details").is_none());
        let (status, value) = body_json(ApiError::forbidden("用户权限不足")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(value["code"], "forbidden");
    }

    #[tokio::test]
    async fn internal_errors_never_leak_source_detail() {
        let (status, value) = body_json(ApiError::internal("database password leaked")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(value["code"], "internal_error");
        assert!(!value.to_string().contains("database password"));
    }

    #[test]
    fn status_accessors_are_stable() {
        let error = ApiError::not_found("缺失");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        assert_eq!(error.code(), "not_found");
        assert_eq!(error.message(), "缺失");
    }
}
