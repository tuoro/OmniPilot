use serde_json::{Value, json};

use crate::error::ApiError;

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
