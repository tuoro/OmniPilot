//! 对第三方 JSON 的宽容取值辅助函数。
//!
//! TMDB 与豆瓣的响应都可能出现缺字段、`null`、数字/字符串混用等情况；
//! 这里统一把异常形态降级为 `None` / 空集合，绝不 panic。

use serde_json::Value;

/// 取非空字符串（数字会转成字符串）；空白字符串视为缺失。
pub(crate) fn non_empty_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// 取无符号整数（容忍数字字符串与浮点数）。
pub(crate) fn u64_value(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64().or_else(|| {
            let float = number.as_f64()?;
            if float.is_finite() && float >= 0.0 && float <= u64::MAX as f64 {
                Some(float.trunc() as u64)
            } else {
                None
            }
        }),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// 取 `u32`（超出范围或非数字时返回 `None`）。
pub(crate) fn u32_value(value: Option<&Value>) -> Option<u32> {
    u64_value(value).and_then(|number| u32::try_from(number).ok())
}

/// 取有限浮点数（容忍数字字符串）。
pub(crate) fn f64_value(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64().filter(|float| float.is_finite()),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|float| float.is_finite()),
        _ => None,
    }
}

/// 取数组元素；非数组返回空切片。
pub(crate) fn array_items(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// 取字符串数组；数组元素可以是字符串、数字，或带 `name` / `title` 的对象。
pub(crate) fn string_list(value: Option<&Value>) -> Vec<String> {
    array_items(value)
        .iter()
        .filter_map(|item| match item {
            Value::String(_) | Value::Number(_) => non_empty_string(Some(item)),
            Value::Object(_) => {
                non_empty_string(item.get("name")).or_else(|| non_empty_string(item.get("title")))
            }
            _ => None,
        })
        .collect()
}

/// 从 `YYYY-MM-DD` 形式的日期中取前 4 位年份（必须是 4 位数字）。
pub(crate) fn year_from_date(value: Option<&Value>) -> Option<String> {
    let text = non_empty_string(value)?;
    let candidate = text.get(..4)?;
    candidate
        .chars()
        .all(|character| character.is_ascii_digit())
        .then(|| candidate.to_owned())
}

/// 按顺序在对象上查找第一个非空字符串字段。
pub(crate) fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| non_empty_string(value.get(*key)))
}

/// 从 URL 或图片对象（`large` / `url` / `medium` / `normal` / `small`）中取图片地址。
pub(crate) fn image_url(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(_) | Value::Number(_) => non_empty_string(value),
        Value::Object(object) => {
            for key in ["large", "url", "medium", "normal", "small"] {
                if let Some(found) = non_empty_string(object.get(key)) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}
