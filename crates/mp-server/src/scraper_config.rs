use std::time::Duration;

use mp_clients::{DoubanConfig, ScraperConfig, TmdbConfig, validate_base_url};
use serde_json::Value;

use crate::state::{AppState, get_config_cached};

const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
const DEFAULT_DOUBAN_BASE_URL: &str = "https://frodo.douban.com/api/v2";
const MAX_DOMAIN_BYTES: usize = 2048;
const MAX_SECRET_BYTES: usize = 4096;
const MAX_LANGUAGE_BYTES: usize = 16;

fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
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
    match get_config_cached(state, key).await {
        Ok(value) => value,
        Err(error) => {
            eprintln!("failed to load system setting {key}: {error}");
            None
        }
    }
}

async fn string_setting(state: &AppState, key: &str, env_keys: &[&str]) -> Option<String> {
    match config_value(state, key).await {
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => env_first(env_keys),
    }
}

async fn tri_state_bool_setting(state: &AppState, key: &str, env_keys: &[&str]) -> Option<bool> {
    match config_value(state, key).await {
        Some(Value::Null) | None => env_first(env_keys).and_then(|value| parse_bool_str(&value)),
        Some(value) => parse_bool_value(&value)
            .or_else(|| env_first(env_keys).and_then(|text| parse_bool_str(&text))),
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
        // Scheme is case-insensitive per RFC 3986; normalize it to lowercase so
        // `HTTP://` / `HTTPS://` are accepted and the TMDB `/3` check still works.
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

/// Resolve scraper settings from cached `systemconfig` values with `OMNIPILOT_*`/legacy
/// environment variable fallbacks. Missing configuration leaves both providers disabled.
pub(crate) async fn load_scraper_config(state: &AppState) -> ScraperConfig {
    let tmdb_api_key = string_setting(
        state,
        "TMDB_API_KEY",
        &["OMNIPILOT_TMDB_API_KEY", "TMDB_API_KEY"],
    )
    .await;
    let tmdb_token = string_setting(
        state,
        "TMDB_API_TOKEN",
        &[
            "OMNIPILOT_TMDB_API_TOKEN",
            "OMNIPILOT_TMDB_BEARER_TOKEN",
            "TMDB_API_TOKEN",
        ],
    )
    .await;
    let tmdb_domain = string_setting(
        state,
        "TMDB_API_DOMAIN",
        &["OMNIPILOT_TMDB_API_DOMAIN", "TMDB_API_DOMAIN"],
    )
    .await;
    let douban_domain = string_setting(
        state,
        "DOUBAN_API_DOMAIN",
        &["OMNIPILOT_DOUBAN_API_DOMAIN", "DOUBAN_API_DOMAIN"],
    )
    .await;
    let douban_flag = tri_state_bool_setting(
        state,
        "DOUBAN_ENABLED",
        &["OMNIPILOT_DOUBAN_ENABLED", "DOUBAN_ENABLED"],
    )
    .await;
    let language = string_setting(
        state,
        "TMDB_LANGUAGE",
        &["OMNIPILOT_TMDB_LANGUAGE", "TMDB_LANGUAGE"],
    )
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
            eprintln!("invalid TMDB_API_DOMAIN ignored: {error}");
            DEFAULT_TMDB_BASE_URL.to_owned()
        });
    let explicit_douban = douban_domain.is_some();
    let douban_base_url =
        normalize_base_url(douban_domain.as_deref(), DEFAULT_DOUBAN_BASE_URL, false)
            .unwrap_or_else(|error| {
                eprintln!("invalid DOUBAN_API_DOMAIN ignored: {error}");
                DEFAULT_DOUBAN_BASE_URL.to_owned()
            });

    // A TMDB v4 read access token is a JWT (starts with `eyJ`). Treat such a value
    // supplied as the API key as a bearer token; classic v3 keys stay query params.
    let (api_key, bearer_token) = match (tmdb_api_key, tmdb_token) {
        (Some(key), token) if key.starts_with("eyJ") => (None, token.or(Some(key))),
        (key, token) => (key, token),
    };

    let tmdb = api_key
        .clone()
        .or_else(|| bearer_token.clone())
        .map(|_| TmdbConfig {
            base_url: tmdb_base_url,
            api_key,
            bearer_token,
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

/// Re-read cached settings and atomically swap the scraper configuration.
pub(crate) async fn reload_scraper_config(state: &AppState) {
    let config = load_scraper_config(state).await;
    state.scraper.update_config(config);
}

/// Validate a scraper-related systemconfig value before it is persisted.
pub(crate) fn validate_scraper_setting(key: &str, value: &Value) -> Result<(), String> {
    match key {
        "TMDB_API_KEY" | "TMDB_API_TOKEN" => validate_secret(value),
        "TMDB_API_DOMAIN" => validate_domain(value, true),
        "DOUBAN_API_DOMAIN" => validate_domain(value, false),
        "TMDB_LANGUAGE" => validate_language(value),
        "DOUBAN_ENABLED" => validate_bool_setting(value),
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
                return Err("TMDB_LANGUAGE 长度须为 1 至 16 字节".to_owned());
            }
            if !trimmed
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err("TMDB_LANGUAGE 只能包含字母、数字、连字符和下划线".to_owned());
            }
            Ok(())
        }
        _ => Err("TMDB_LANGUAGE 必须为字符串或 null".to_owned()),
    }
}

fn validate_bool_setting(value: &Value) -> Result<(), String> {
    match value {
        Value::Null | Value::Bool(_) => Ok(()),
        Value::String(text) if parse_bool_str(text).is_some() => Ok(()),
        _ => Err("DOUBAN_ENABLED 必须为布尔值、true/false 字符串或 null".to_owned()),
    }
}

/// Whether changing this systemconfig key should trigger a scraper reload.
pub(crate) fn is_scraper_setting(key: &str) -> bool {
    matches!(
        key,
        "TMDB_API_KEY"
            | "TMDB_API_TOKEN"
            | "TMDB_API_DOMAIN"
            | "DOUBAN_API_DOMAIN"
            | "DOUBAN_ENABLED"
            | "TMDB_LANGUAGE"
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
