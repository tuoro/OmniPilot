//! 配置脱敏与公共校验辅助。

use serde_json::{Map, Value};
use url::Url;

/// 判断配置键名是否属于敏感字段。
#[must_use]
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    normalized == "key"
        || normalized == "headers"
        || normalized == "body"
        || normalized == "passkey"
        || normalized == "device_key"
        || normalized == "access_key"
        || normalized == "signing_key"
        || normalized.contains("secret")
        || normalized.contains("token")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("cookie")
        || normalized.contains("authorization")
        || normalized.contains("api_key")
        || normalized.contains("apikey")
        || normalized.contains("credential")
        || normalized.contains("private_key")
        || normalized.ends_with("_key")
}

const SAFE_PATH_SEGMENTS: [&str; 19] = [
    "api", "v1", "v2", "services", "hooks", "hook", "webhooks", "webhook", "notify", "send",
    "cgi-bin", "file", "files", "download", "upload", "messages", "message", "bot", "r",
];

/// 判断 URL 的路径或查询串是否携带凭据（用于 `has_secret`）。
fn url_has_secret(parsed: &Url) -> bool {
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return true;
    }
    if parsed.query_pairs().any(|(_, value)| !value.is_empty()) {
        return true;
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segments| segments.filter(|segment| !segment.is_empty()).collect())
        .unwrap_or_default();
    match segments.first() {
        None => false,
        Some(first) => !SAFE_PATH_SEGMENTS.contains(first) || segments.len() > 1,
    }
}

/// 收集 URL 出站错误脱敏所需的原始 URL、路径段与查询值（绝不用于展示）。
#[must_use]
pub fn url_secrets(parsed: &Url) -> Vec<String> {
    let mut secrets = vec![parsed.as_str().to_owned()];
    if !parsed.username().is_empty() {
        secrets.push(parsed.username().to_owned());
    }
    if let Some(password) = parsed.password() {
        secrets.push(password.to_owned());
    }
    for segment in parsed.path_segments().into_iter().flatten() {
        if !segment.is_empty() {
            secrets.push(segment.to_owned());
        }
    }
    for (_, value) in parsed.query_pairs() {
        if !value.is_empty() {
            secrets.push(value.into_owned());
        }
    }
    if let Some(fragment) = parsed.fragment() {
        if !fragment.is_empty() {
            secrets.push(fragment.to_owned());
        }
    }
    secrets
}

/// 脱敏 URL 的 userinfo、路径 token 与查询串值，保留 scheme/host 与安全首段路径。
#[must_use]
pub fn redact_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return omni_core::REDACTED.to_owned();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    let segments: Vec<String> = parsed
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let safe_first = segments
        .first()
        .is_some_and(|segment| SAFE_PATH_SEGMENTS.contains(&segment.as_str()));
    let redacted_path = match segments.first() {
        None => "/".to_owned(),
        Some(_) if safe_first && segments.len() == 1 => format!("/{}", segments[0]),
        Some(_) if safe_first => format!("/{}/{}", segments[0], omni_core::REDACTED),
        Some(_) => format!("/{}", omni_core::REDACTED),
    };
    parsed.set_path(&redacted_path);
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(key, value)| {
            (
                key.into_owned(),
                if value.is_empty() {
                    String::new()
                } else {
                    omni_core::REDACTED.to_owned()
                },
            )
        })
        .collect();
    if !pairs.is_empty() {
        parsed.query_pairs_mut().clear().extend_pairs(
            pairs
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
    } else if parsed.query().is_some() {
        parsed.set_query(None);
    }
    if parsed.fragment().is_some() {
        parsed.set_fragment(Some(omni_core::REDACTED));
    }
    parsed.to_string()
}

/// 递归脱敏配置 JSON：敏感键值替换为 `omni_core::REDACTED`，URL 查询串值脱敏。
#[must_use]
pub fn redact_config(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut output = Map::with_capacity(map.len());
            for (key, item) in map {
                let redacted = if is_sensitive_key(key) {
                    if item.is_null() {
                        Value::Null
                    } else {
                        Value::String(omni_core::REDACTED.to_owned())
                    }
                } else if key.to_ascii_lowercase().contains("url")
                    || item.as_str().is_some_and(|raw| {
                        raw.get(..8)
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
                            || raw
                                .get(..7)
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
                    })
                {
                    match item {
                        Value::String(raw) => Value::String(redact_url(raw)),
                        other => redact_config(other),
                    }
                } else {
                    redact_config(item)
                };
                output.insert(key.clone(), redacted);
            }
            Value::Object(output)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_config).collect()),
        other => other.clone(),
    }
}

/// 配置中是否存在非空敏感字段（用于 `has_secret` 摘要）。
#[must_use]
pub fn config_has_secret(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, item)| {
            if is_sensitive_key(key) {
                !item.is_null() && item.as_str().is_none_or(|text| !text.is_empty())
            } else if let Some(text) = item.as_str() {
                Url::parse(text).is_ok_and(|parsed| url_has_secret(&parsed))
            } else {
                config_has_secret(item)
            }
        }),
        Value::Array(items) => items.iter().any(config_has_secret),
        _ => false,
    }
}

/// 截断 UTF-8 文本到指定字节数（保证字符边界）。
#[must_use]
pub fn truncate_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_owned()
}
