use std::time::Duration;

use omni_clients::{DoubanConfig, ScraperConfig, TmdbConfig, validate_base_url};
use serde_json::Value;

use crate::state::{AppState, get_setting_cached};

const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
const DEFAULT_DOUBAN_BASE_URL: &str = "https://frodo.douban.com/api/v2";
const MAX_DOMAIN_BYTES: usize = 2048;
const MAX_SECRET_BYTES: usize = 4096;
const MAX_LANGUAGE_BYTES: usize = 16;

fn env_value(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_bool_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => parse_bool_str(text),
        _ => None,
    }
}

async fn config_value(state: &AppState, key: &str) -> Option<Value> {
    match get_setting_cached(state, key).await {
        Ok(value) => value,
        Err(error) => {
            eprintln!("failed to load system setting {key}: {error}");
            None
        }
    }
}

async fn string_setting(state: &AppState, key: &str, env_key: &str) -> Option<String> {
    match config_value(state, key).await {
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => env_value(env_key),
    }
}

async fn tri_state_bool_setting(state: &AppState, key: &str, env_key: &str) -> Option<bool> {
    match config_value(state, key).await {
        Some(Value::Null) | None => env_value(env_key).and_then(|value| parse_bool_str(&value)),
        Some(value) => parse_bool_value(&value)
            .or_else(|| env_value(env_key).and_then(|text| parse_bool_str(&text))),
    }
}

fn normalize_base_url(
    raw: Option<&str>,
    default: &str,
    append_v3_for_tmdb: bool,
) -> Result<String, String> {
    let value = raw.unwrap_or(default).trim().trim_end_matches('/');
    if value.is_empty() {
        return Err("base_url 不能为空".to_owned());
    }
    if value.len() > MAX_DOMAIN_BYTES {
        return Err("base_url 长度不能超过 2048 字节".to_owned());
    }
    if value.chars().any(char::is_control) {
        return Err("base_url 不能包含控制字符".to_owned());
    }
    let lower = value.to_ascii_lowercase();
    let with_scheme = if lower.starts_with("http://") || lower.starts_with("https://") {
        match value.split_once("://") {
            Some((scheme, rest)) => format!("{}://{}", scheme.to_ascii_lowercase(), rest),
            None => value.to_owned(),
        }
    } else if lower.contains("://") {
        return Err("base_url 仅支持 http/https 协议".to_owned());
    } else {
        format!("https://{value}")
    };
    let normalized = if append_v3_for_tmdb && with_scheme == "https://api.themoviedb.org" {
        format!("{with_scheme}/3")
    } else {
        with_scheme
    };
    validate_base_url(&normalized).map_err(|error| format!("base_url 不合法: {error}"))?;
    Ok(normalized)
}

/// 从缓存设置与 `OMNIPILOT_*` 环境变量解析刮削器配置。
///
/// 显式区分 `tmdb.api_key` 与 `tmdb.bearer_token`，不再根据 `eyJ` 前缀猜测类型。
/// 未配置任何 TMDB 凭据时保持禁用；豆瓣默认在显式配置或 TMDB 可用时启用。
pub(crate) async fn load_scraper_config(state: &AppState) -> ScraperConfig {
    let tmdb_api_key = string_setting(state, "tmdb.api_key", "OMNIPILOT_TMDB_API_KEY").await;
    let tmdb_token =
        string_setting(state, "tmdb.bearer_token", "OMNIPILOT_TMDB_BEARER_TOKEN").await;
    let tmdb_domain = string_setting(state, "tmdb.base_url", "OMNIPILOT_TMDB_BASE_URL").await;
    let douban_domain = string_setting(state, "douban.base_url", "OMNIPILOT_DOUBAN_BASE_URL").await;
    let douban_flag =
        tri_state_bool_setting(state, "douban.enabled", "OMNIPILOT_DOUBAN_ENABLED").await;
    let language = string_setting(state, "tmdb.language", "OMNIPILOT_TMDB_LANGUAGE")
        .await
        .filter(|value| {
            !value.is_empty()
                && value.len() <= MAX_LANGUAGE_BYTES
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .unwrap_or_else(|| "zh-CN".to_owned());

    let tmdb_base_url = normalize_base_url(tmdb_domain.as_deref(), DEFAULT_TMDB_BASE_URL, true)
        .unwrap_or_else(|error| {
            eprintln!("invalid tmdb.base_url ignored: {error}");
            DEFAULT_TMDB_BASE_URL.to_owned()
        });
    let explicit_douban = douban_domain.is_some();
    let douban_base_url =
        normalize_base_url(douban_domain.as_deref(), DEFAULT_DOUBAN_BASE_URL, false)
            .unwrap_or_else(|error| {
                eprintln!("invalid douban.base_url ignored: {error}");
                DEFAULT_DOUBAN_BASE_URL.to_owned()
            });

    let tmdb = tmdb_api_key
        .clone()
        .or_else(|| tmdb_token.clone())
        .map(|_| TmdbConfig {
            base_url: tmdb_base_url,
            api_key: tmdb_api_key,
            bearer_token: tmdb_token,
            language,
            timeout: Duration::from_secs(8),
        });
    let tmdb_configured = tmdb.is_some();
    let douban_enabled = match douban_flag {
        Some(false) => false,
        Some(true) => true,
        None => explicit_douban || tmdb_configured,
    };

    ScraperConfig {
        tmdb,
        douban: DoubanConfig {
            base_url: douban_base_url,
            timeout: Duration::from_secs(8),
            enabled: douban_enabled,
        },
        ..ScraperConfig::default()
    }
}

/// 重新读取缓存设置并原子替换刮削器配置。
pub(crate) async fn reload_scraper_config(state: &AppState) {
    let config = load_scraper_config(state).await;
    state.scraper.update_config(config);
}

/// 校验可写入的设置值。
pub(crate) fn validate_scraper_setting(key: &str, value: &Value) -> Result<(), String> {
    match key {
        "tmdb.api_key" | "tmdb.bearer_token" => validate_secret(value),
        "tmdb.base_url" => validate_domain(value, true),
        "douban.base_url" => validate_domain(value, false),
        "tmdb.language" => validate_language(value),
        "douban.enabled" => validate_bool_setting(value),
        _ => Ok(()),
    }
}

fn validate_secret(value: &Value) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(secret) => {
            if secret.len() > MAX_SECRET_BYTES {
                return Err("密钥长度不能超过 4096 字节".to_owned());
            }
            if secret.chars().any(char::is_control) {
                return Err("密钥不能包含控制字符".to_owned());
            }
            Ok(())
        }
        _ => Err("密钥必须为字符串或 null".to_owned()),
    }
}

fn validate_domain(value: &Value, tmdb: bool) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("base_url 不能为空".to_owned());
            }
            let default = if tmdb {
                DEFAULT_TMDB_BASE_URL
            } else {
                DEFAULT_DOUBAN_BASE_URL
            };
            normalize_base_url(Some(trimmed), default, tmdb).map(|_| ())
        }
        _ => Err("base_url 必须为字符串或 null".to_owned()),
    }
}

fn validate_language(value: &Value) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_LANGUAGE_BYTES {
                return Err("tmdb.language 长度须为 1 至 16 字节".to_owned());
            }
            if !trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err("tmdb.language 只能包含字母、数字、连字符和下划线".to_owned());
            }
            Ok(())
        }
        _ => Err("tmdb.language 必须为字符串或 null".to_owned()),
    }
}

fn validate_bool_setting(value: &Value) -> Result<(), String> {
    match value {
        Value::Null | Value::Bool(_) => Ok(()),
        Value::String(text) if parse_bool_str(text).is_some() => Ok(()),
        _ => Err("douban.enabled 必须为布尔值、true/false 字符串或 null".to_owned()),
    }
}

/// 该设置键变更后是否应触发刮削器重载。
pub(crate) fn is_scraper_setting(key: &str) -> bool {
    matches!(
        key,
        "tmdb.api_key"
            | "tmdb.bearer_token"
            | "tmdb.base_url"
            | "douban.base_url"
            | "douban.enabled"
            | "tmdb.language"
    )
}

#[cfg(test)]
mod tests {
    use super::normalize_base_url;

    #[test]
    fn base_url_scheme_is_case_insensitive() {
        assert_eq!(
            normalize_base_url(Some("HTTP://example.com/api/"), "https://default", false)
                .expect("uppercase http scheme is accepted"),
            "http://example.com/api"
        );
        assert_eq!(
            normalize_base_url(Some("HTTPS://api.themoviedb.org"), "https://default", true)
                .expect("uppercase https scheme is accepted"),
            "https://api.themoviedb.org/3"
        );
        assert!(normalize_base_url(Some("FTP://example.com"), "https://default", false).is_err());
    }
}
