//! `cookiecloud.blacklist` 的写时校验与读时兼容解析。
//!
//! 写入保持原有存储形态（String 或 Array）不变：数组元素不按逗号再拆分，
//! 字符串按逗号拆分。读时仍宽松兼容旧库与环境变量中的历史形态。

use serde_json::Value;

use crate::api::validation::field_error;
use crate::error::ApiError;

/// 黑名单最大条目数。
pub(crate) const MAX_BLACKLIST_ENTRIES: usize = 64;
/// 单条黑名单最大字节数。
pub(crate) const MAX_BLACKLIST_ENTRY_BYTES: usize = 253;
/// 黑名单有效条目总字节数上限。
pub(crate) const MAX_BLACKLIST_TOTAL_BYTES: usize = 16_192;

/// 写时严格校验 `cookiecloud.blacklist`：
///
/// - 顶层仅允许 `null`、字符串或数组；
/// - 数组原始元素数 ≤ 64，元素必须为字符串（否则 422 定位到 `["body","value",i]`），
///   元素内部不再按逗号拆分；
/// - 字符串按逗号拆分；
/// - 每项 `trim()` 后非空条目的字节长 ≤ 253，有效条目总字节 ≤ 16192。
pub(crate) fn validate_cookiecloud_blacklist(value: &Value) -> Result<(), ApiError> {
    match value {
        Value::Null => Ok(()),
        Value::String(raw) => {
            let mut entries: Vec<&str> = Vec::new();
            for token in raw.split(',') {
                if token.bytes().any(|byte| byte.is_ascii_control()) {
                    return Err(field_error(
                        "body",
                        "value",
                        "cookiecloud.blacklist 不能包含 ASCII 控制字符",
                    ));
                }
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.len() > MAX_BLACKLIST_ENTRY_BYTES {
                    return Err(field_error(
                        "body",
                        "value",
                        format!(
                            "cookiecloud.blacklist 单项长度不能超过 {MAX_BLACKLIST_ENTRY_BYTES} 字节"
                        ),
                    ));
                }
                entries.push(trimmed);
                if entries.len() > MAX_BLACKLIST_ENTRIES {
                    return Err(field_error(
                        "body",
                        "value",
                        format!("cookiecloud.blacklist 最多包含 {MAX_BLACKLIST_ENTRIES} 项"),
                    ));
                }
            }
            validate_total_bytes(entries.iter().map(|entry| entry.len()))
        }
        Value::Array(items) => {
            if items.len() > MAX_BLACKLIST_ENTRIES {
                return Err(field_error(
                    "body",
                    "value",
                    format!("cookiecloud.blacklist 最多包含 {MAX_BLACKLIST_ENTRIES} 项"),
                ));
            }
            let mut entries: Vec<&str> = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let Value::String(raw) = item else {
                    return Err(ApiError::validation(
                        vec!["body".to_owned(), "value".to_owned(), index.to_string()],
                        "cookiecloud.blacklist 数组元素必须为字符串",
                        "value_error",
                    ));
                };
                if raw.bytes().any(|byte| byte.is_ascii_control()) {
                    return Err(ApiError::validation(
                        vec!["body".to_owned(), "value".to_owned(), index.to_string()],
                        "cookiecloud.blacklist 不能包含 ASCII 控制字符",
                        "value_error",
                    ));
                }
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.len() > MAX_BLACKLIST_ENTRY_BYTES {
                    return Err(ApiError::validation(
                        vec!["body".to_owned(), "value".to_owned(), index.to_string()],
                        format!(
                            "cookiecloud.blacklist 单项长度不能超过 {MAX_BLACKLIST_ENTRY_BYTES} 字节"
                        ),
                        "value_error",
                    ));
                }
                entries.push(trimmed);
            }
            validate_total_bytes(entries.iter().map(|entry| entry.len()))
        }
        _ => Err(field_error(
            "body",
            "value",
            "cookiecloud.blacklist 必须为字符串、数组或 null",
        )),
    }
}

fn validate_total_bytes(lengths: impl Iterator<Item = usize>) -> Result<(), ApiError> {
    let total = lengths.fold(0_usize, usize::saturating_add);
    if total > MAX_BLACKLIST_TOTAL_BYTES {
        return Err(field_error(
            "body",
            "value",
            format!(
                "cookiecloud.blacklist 有效条目总长度不能超过 {MAX_BLACKLIST_TOTAL_BYTES} 字节"
            ),
        ));
    }
    Ok(())
}

/// 读时宽松解析（兼容旧库/环境变量）：忽略非字符串数组元素、空条目与超长条目，
/// 最多返回 [`MAX_BLACKLIST_ENTRIES`] 项。
pub(crate) fn parse_blacklist(value: Option<Value>) -> Vec<String> {
    let mut entries = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= MAX_BLACKLIST_ENTRY_BYTES
            && entries.len() < MAX_BLACKLIST_ENTRIES
        {
            entries.push(trimmed.to_owned());
        }
    };
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    push(text);
                }
            }
        }
        Some(Value::String(text)) => {
            for token in text.split(',') {
                push(token);
            }
        }
        _ => {}
    }
    entries
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        MAX_BLACKLIST_ENTRIES, MAX_BLACKLIST_ENTRY_BYTES, MAX_BLACKLIST_TOTAL_BYTES,
        parse_blacklist, validate_cookiecloud_blacklist,
    };

    #[test]
    fn accepts_null_string_and_array_forms() {
        assert!(validate_cookiecloud_blacklist(&json!(null)).is_ok());
        assert!(validate_cookiecloud_blacklist(&json!("a.com,b.com")).is_ok());
        assert!(validate_cookiecloud_blacklist(&json!(["a.com", "b.com"])).is_ok());
        assert!(validate_cookiecloud_blacklist(&json!([])).is_ok());
    }

    #[test]
    fn enforces_entry_count_limits() {
        let at_limit: Vec<String> = (0..MAX_BLACKLIST_ENTRIES)
            .map(|index| format!("a{index}.com"))
            .collect();
        assert!(validate_cookiecloud_blacklist(&json!(at_limit)).is_ok());
        let mut over_limit = at_limit.clone();
        over_limit.push("overflow.com".to_owned());
        let error = validate_cookiecloud_blacklist(&json!(over_limit)).expect_err("65 entries");
        let response = axum::response::IntoResponse::into_response(error);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );

        let string_at_limit = (0..MAX_BLACKLIST_ENTRIES)
            .map(|index| format!("a{index}.com"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(validate_cookiecloud_blacklist(&json!(string_at_limit)).is_ok());
        let string_over = format!("{string_at_limit},overflow.com");
        assert!(validate_cookiecloud_blacklist(&json!(string_over)).is_err());
    }

    #[test]
    fn enforces_entry_byte_limits_with_utf8() {
        let at_limit = "é".repeat(MAX_BLACKLIST_ENTRY_BYTES / 2);
        assert_eq!(at_limit.len(), 252);
        assert!(validate_cookiecloud_blacklist(&json!(at_limit.clone())).is_ok());
        let over = format!("{at_limit}x");
        assert_eq!(over.len(), 253);
        assert!(validate_cookiecloud_blacklist(&json!(over.clone())).is_ok());
        let too_long = format!("{over}x");
        assert_eq!(too_long.len(), 254);
        assert!(validate_cookiecloud_blacklist(&json!(too_long)).is_err());
        assert!(validate_cookiecloud_blacklist(&json!([too_long])).is_err());
    }

    #[tokio::test]
    async fn non_string_array_elements_report_exact_location() {
        let error = validate_cookiecloud_blacklist(&json!(["ok.com", 42, null]))
            .expect_err("non-string element");
        let response = axum::response::IntoResponse::into_response(error);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["details"][0]["location"][0], "body");
        assert_eq!(value["details"][0]["location"][1], "value");
        assert_eq!(value["details"][0]["location"][2], "1");
    }

    #[test]
    fn array_elements_are_not_split_by_commas() {
        let value = json!(["a.com,b.com"]);
        assert!(validate_cookiecloud_blacklist(&value).is_ok());
        let parsed = parse_blacklist(Some(value));
        assert_eq!(parsed, vec!["a.com,b.com".to_owned()]);
    }

    #[test]
    fn total_byte_limit_is_enforced() {
        assert_eq!(
            MAX_BLACKLIST_ENTRIES * MAX_BLACKLIST_ENTRY_BYTES,
            MAX_BLACKLIST_TOTAL_BYTES
        );
        let entry = "x".repeat(MAX_BLACKLIST_ENTRY_BYTES);
        let entries = vec![entry; MAX_BLACKLIST_ENTRIES];
        assert!(validate_cookiecloud_blacklist(&json!(entries)).is_ok());
        let string_entries = (0..MAX_BLACKLIST_ENTRIES)
            .map(|_| "x".repeat(MAX_BLACKLIST_ENTRY_BYTES))
            .collect::<Vec<_>>()
            .join(",");
        assert!(validate_cookiecloud_blacklist(&json!(string_entries)).is_ok());
    }

    #[test]
    fn rejects_control_characters_with_unprocessable_entity() {
        for value in [
            json!("a.com\nb.com"),
            json!("a.com\tb.com"),
            json!("a.com\x00b.com"),
            json!("a.com\x7fb.com"),
            json!(["ok.com", "bad\x01.com"]),
            json!(["\n"]),
        ] {
            let error = match validate_cookiecloud_blacklist(&value) {
                Ok(()) => panic!("control character value must be rejected: {value}"),
                Err(error) => error,
            };
            let response = axum::response::IntoResponse::into_response(error);
            assert_eq!(
                response.status(),
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "value {value}"
            );
        }
    }

    #[test]
    fn validates_max_comma_string_linearly() {
        let value = Value::String(",".repeat(65_534));
        let started = std::time::Instant::now();
        assert!(validate_cookiecloud_blacklist(&value).is_ok());
        let elapsed = started.elapsed();
        let budget_ms = if cfg!(debug_assertions) { 50 } else { 10 };
        assert!(
            elapsed < std::time::Duration::from_millis(budget_ms),
            "65,534-comma blacklist validation took {elapsed:?} (budget {budget_ms} ms)"
        );
    }

    #[test]
    fn parse_blacklist_stays_lenient_for_legacy_values() {
        assert_eq!(
            parse_blacklist(Some(json!(" a.com , , b.com "))),
            vec!["a.com".to_owned(), "b.com".to_owned()]
        );
        assert_eq!(
            parse_blacklist(Some(json!(["a.com", 1, null, " b.com "]))),
            vec!["a.com".to_owned(), "b.com".to_owned()]
        );
        assert_eq!(parse_blacklist(Some(json!(42))), Vec::<String>::new());
        assert_eq!(parse_blacklist(None), Vec::<String>::new());
        let many = (0..100).map(|i| format!("d{i}.com")).collect::<Vec<_>>();
        assert_eq!(
            parse_blacklist(Some(json!(many))).len(),
            MAX_BLACKLIST_ENTRIES
        );
    }
}
