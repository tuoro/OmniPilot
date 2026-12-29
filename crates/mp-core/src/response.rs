use serde::{Deserialize, Serialize};

/// 与上游 `Response[T]` 对齐的统一接口响应壳。
///
/// JSON 形状固定为 `{ "success": bool, "message": string, "data": T | null }`，
/// 其中 `message` 默认空串，`data` 缺省为 `null`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiResponse<T> {
    /// 业务是否成功。
    pub success: bool,
    /// 面向调用方的消息文本，默认空串。
    #[serde(default)]
    pub message: String,
    /// 业务数据，缺省为 `null`。
    #[serde(default)]
    pub data: Option<T>,
}

impl<T> ApiResponse<T> {
    /// 构造携带业务数据的成功响应。
    #[must_use]
    pub fn ok(data: T) -> Self {
        Self {
            success: true,
            message: String::new(),
            data: Some(data),
        }
    }

    /// 构造不带数据的成功响应。
    #[must_use]
    pub fn success() -> Self {
        Self {
            success: true,
            message: String::new(),
            data: None,
        }
    }

    /// 构造失败响应，`data` 为 `null`。
    #[must_use]
    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            data: None,
        }
    }

    /// 替换消息文本，保留成功标记与数据。
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ApiResponse;

    #[test]
    fn success_with_data_matches_upstream_shape() {
        let response = ApiResponse::ok(json!({"status": "ok"}));
        let encoded = serde_json::to_string(&response).expect("response serializes");
        assert_eq!(
            encoded,
            r#"{"success":true,"message":"","data":{"status":"ok"}}"#
        );
    }

    #[test]
    fn success_without_data_keeps_null_data_field() {
        let response = ApiResponse::<()>::success();
        let encoded = serde_json::to_string(&response).expect("response serializes");
        assert_eq!(encoded, r#"{"success":true,"message":"","data":null}"#);
    }

    #[test]
    fn failure_keeps_empty_data_and_message() {
        let response = ApiResponse::<()>::failure("用户权限不足");
        let encoded = serde_json::to_value(&response).expect("response converts to JSON value");
        assert_eq!(
            encoded,
            json!({"success": false, "message": "用户权限不足", "data": null})
        );
    }

    #[test]
    fn deserialize_uses_empty_message_and_null_data_defaults() {
        let response: ApiResponse<serde_json::Value> =
            serde_json::from_str(r#"{"success":true}"#).expect("defaults apply");
        assert!(response.success);
        assert_eq!(response.message, "");
        assert_eq!(response.data, None);
    }

    #[test]
    fn with_message_preserves_payload() {
        let response = ApiResponse::ok(42).with_message("ok");
        assert!(response.success);
        assert_eq!(response.message, "ok");
        assert_eq!(response.data, Some(42));
    }
}
