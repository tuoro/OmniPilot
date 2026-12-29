use serde_json::{Value, json};

use crate::error::ApiError;

/// 分页查询允许的最大页码，避免异常大的偏移量。
pub(crate) const MAX_PAGE: u32 = 100_000;
/// 逗号分隔站点 ID 列表的最大条目数。
pub(crate) const MAX_SITE_IDS: usize = 200;

/// 构造 422 查询参数解析错误。
pub(crate) fn query_rejection() -> ApiError {
    ApiError::validation(vec![json!("query")], "请求参数不正确", "value_error")
}

/// 构造 422 路径参数解析错误。
pub(crate) fn path_rejection() -> ApiError {
    ApiError::validation(vec![json!("path")], "请求参数不正确", "value_error")
}

/// 构造 422 请求体解析错误。
pub(crate) fn body_rejection() -> ApiError {
    ApiError::validation(vec![json!("body")], "请求参数不正确", "value_error")
}

/// 构造 422 单字段校验错误。
pub(crate) fn field_error(location: &str, field: &str, message: impl Into<String>) -> ApiError {
    ApiError::validation(vec![json!(location), json!(field)], message, "value_error")
}

/// 解析可选的查询文本：去首尾空白，空串归一化为 `None`，超长返回 422。
pub(crate) fn parse_query_text(
    value: Option<&str>,
    field: &str,
    max_bytes: usize,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes {
        return Err(field_error(
            "query",
            field,
            format!("{field} 长度不能超过 {max_bytes} 字节"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// 解析并校验页码：`allow_zero` 为真时 0 是合法的首页（搜索结果页），
/// 否则 0 会被归一化为 1。缺省使用 `default`。
pub(crate) fn parse_page(
    raw: Option<i64>,
    default: u32,
    allow_zero: bool,
) -> Result<u32, ApiError> {
    let Some(value) = raw else {
        return Ok(default);
    };
    let minimum = if allow_zero { 0 } else { 1 };
    if value < i64::from(minimum) {
        return Err(field_error(
            "query",
            "page",
            format!("page 必须大于等于 {minimum}"),
        ));
    }
    if value > i64::from(MAX_PAGE) {
        return Err(field_error(
            "query",
            "page",
            format!("page 不能超过 {MAX_PAGE}"),
        ));
    }
    Ok(u32::try_from(value).unwrap_or(MAX_PAGE))
}

/// 解析并校验每页条数，缺省使用 `default`，范围 `1..=max`。
pub(crate) fn parse_count(raw: Option<i64>, default: u32, max: u32) -> Result<u32, ApiError> {
    let Some(value) = raw else {
        return Ok(default);
    };
    if !(1..=i64::from(max)).contains(&value) {
        return Err(field_error(
            "query",
            "count",
            format!("count 必须在 1 至 {max} 之间"),
        ));
    }
    Ok(u32::try_from(value).unwrap_or(default))
}

/// 解析逗号分隔的站点 ID 列表；空值返回 `None`（不筛选站点）。
/// 非整数、非正整数或条目过多均返回 422。
pub(crate) fn parse_site_ids(raw: Option<&str>) -> Result<Option<Vec<i64>>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut ids = Vec::new();
    for token in trimmed.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Ok(id) = token.parse::<i64>() else {
            return Err(field_error(
                "query",
                "sites",
                "sites 必须为逗号分隔的正整数站点 ID",
            ));
        };
        if id <= 0 {
            return Err(field_error(
                "query",
                "sites",
                "sites 必须为逗号分隔的正整数站点 ID",
            ));
        }
        if !ids.contains(&id) {
            if ids.len() >= MAX_SITE_IDS {
                return Err(field_error(
                    "query",
                    "sites",
                    format!("sites 最多包含 {MAX_SITE_IDS} 个站点"),
                ));
            }
            ids.push(id);
        }
    }
    if ids.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ids))
    }
}

/// 校验密码策略：6..=50 位，且字母、数字、特殊字符（非字母数字且非空白）
/// 至少包含两类。失败返回 422 `ValidationIssue[]`。
pub(crate) fn validate_password(password: &str) -> Result<(), ApiError> {
    let length = password.chars().count();
    let mut has_letter = false;
    let mut has_digit = false;
    let mut has_special = false;
    for character in password.chars() {
        if character.is_ascii_alphabetic() {
            has_letter = true;
        } else if character.is_ascii_digit() {
            has_digit = true;
        } else if !character.is_whitespace() {
            has_special = true;
        }
    }
    let categories = u8::from(has_letter) + u8::from(has_digit) + u8::from(has_special);
    if !(6..=50).contains(&length) || categories < 2 {
        return Err(ApiError::validation(
            vec![json!("body"), json!("password")],
            "密码须为6至50位，并包含字母、数字、特殊字符中的至少两类",
            "value_error",
        ));
    }
    Ok(())
}

/// 确保值是 JSON 对象；`null` 归一化为空对象。
pub(crate) fn normalize_object(value: Value, field: &str) -> Result<Value, ApiError> {
    if value.is_object() {
        Ok(value)
    } else if value.is_null() {
        Ok(json!({}))
    } else {
        Err(ApiError::validation(
            vec![json!("body"), json!(field)],
            format!("{field} 必须为 JSON 对象"),
            "value_error",
        ))
    }
}
