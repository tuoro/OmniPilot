use std::time::Duration;

use omni_clients::{
    DoubanConfig, PreparedScraperUpdate, ScraperConfig, TmdbConfig, validate_base_url,
};
use serde_json::Value;

use crate::api::validation::field_error;
use crate::error::ApiError;
use crate::state::{AppState, SettingOverride};

const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
const DEFAULT_DOUBAN_BASE_URL: &str = "https://frodo.douban.com/api/v2";
const MAX_DOMAIN_BYTES: usize = 2048;
const MAX_SECRET_BYTES: usize = 4096;
const MAX_LANGUAGE_BYTES: usize = 16;

/// 配置构建模式：API 候选严格 fail-closed，进程启动保持宽容回退。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildMode {
    /// API 预构建：非法配置（含非法 env fallback）直接报错，绝不静默降级。
    Strict,
    /// 进程启动：非法历史值/环境变量记录日志并回退默认值。
    Lenient,
}

fn env_value(env_lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env_lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn invalid_or_default<T>(mode: BuildMode, message: String, fallback: T) -> Result<T, String> {
    match mode {
        BuildMode::Strict => Err(message),
        BuildMode::Lenient => {
            eprintln!("{message} ignored");
            Ok(fallback)
        }
    }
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

/// 存储中与刮削器相关的原始设置值（未合并 env fallback）。
struct RawScraperSettings {
    tmdb_api_key: Option<Value>,
    tmdb_bearer_token: Option<Value>,
    tmdb_domain: Option<Value>,
    douban_domain: Option<Value>,
    douban_flag: Option<Value>,
    language: Option<Value>,
}

impl RawScraperSettings {
    fn empty() -> Self {
        Self {
            tmdb_api_key: None,
            tmdb_bearer_token: None,
            tmdb_domain: None,
            douban_domain: None,
            douban_flag: None,
            language: None,
        }
    }
}

async fn read_raw_setting(
    state: &AppState,
    key: &str,
    override_key: Option<&str>,
    setting_override: Option<&SettingOverride>,
) -> Result<Option<Value>, ApiError> {
    if override_key == Some(key) {
        if let Some(setting_override) = setting_override {
            // 目标键正被本次 PUT/DELETE 覆盖或移除：跳过读取旧行，损坏密文也可自愈。
            return Ok(setting_override.apply(None));
        }
    }
    state
        .system_settings
        .get(key)
        .await
        .map_err(ApiError::internal)
}

async fn read_raw_settings(
    state: &AppState,
    override_key: Option<&str>,
    setting_override: Option<&SettingOverride>,
) -> Result<RawScraperSettings, ApiError> {
    Ok(RawScraperSettings {
        tmdb_api_key: read_raw_setting(state, "tmdb.api_key", override_key, setting_override)
            .await?,
        tmdb_bearer_token: read_raw_setting(
            state,
            "tmdb.bearer_token",
            override_key,
            setting_override,
        )
        .await?,
        tmdb_domain: read_raw_setting(state, "tmdb.base_url", override_key, setting_override)
            .await?,
        douban_domain: read_raw_setting(state, "douban.base_url", override_key, setting_override)
            .await?,
        douban_flag: read_raw_setting(state, "douban.enabled", override_key, setting_override)
            .await?,
        language: read_raw_setting(state, "tmdb.language", override_key, setting_override).await?,
    })
}

fn string_setting_from(
    stored: Option<Value>,
    env_key: &str,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    match stored {
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => env_value(env_lookup, env_key),
    }
}

fn parse_bool_env(
    env_lookup: &impl Fn(&str) -> Option<String>,
    env_key: &str,
    mode: BuildMode,
) -> Result<Option<bool>, String> {
    let Some(raw) = env_value(env_lookup, env_key) else {
        return Ok(None);
    };
    match parse_bool_str(&raw) {
        Some(flag) => Ok(Some(flag)),
        None => invalid_or_default(mode, format!("invalid {env_key} value"), None),
    }
}

fn tri_state_bool_setting_from(
    stored: Option<Value>,
    env_key: &str,
    env_lookup: &impl Fn(&str) -> Option<String>,
    mode: BuildMode,
) -> Result<Option<bool>, String> {
    match stored {
        Some(Value::Null) | None => parse_bool_env(env_lookup, env_key, mode),
        Some(value) => match parse_bool_value(&value) {
            Some(flag) => Ok(Some(flag)),
            None => match env_value(env_lookup, env_key) {
                Some(raw) => match parse_bool_str(&raw) {
                    Some(flag) => Ok(Some(flag)),
                    None => invalid_or_default(mode, format!("invalid {env_key} value"), None),
                },
                None => invalid_or_default(mode, "invalid douban.enabled value".to_owned(), None),
            },
        },
    }
}

fn resolve_language(
    stored: Option<Value>,
    env_key: &str,
    env_lookup: &impl Fn(&str) -> Option<String>,
    mode: BuildMode,
) -> Result<String, String> {
    let Some(value) = string_setting_from(stored, env_key, env_lookup) else {
        return Ok("zh-CN".to_owned());
    };
    if value.len() <= MAX_LANGUAGE_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(value)
    } else {
        invalid_or_default(
            mode,
            "invalid tmdb.language value".to_owned(),
            "zh-CN".to_owned(),
        )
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

/// 从原始设置值与 `OMNIPILOT_*` 环境变量解析刮削器配置。
///
/// 显式区分 `tmdb.api_key` 与 `tmdb.bearer_token`，不再根据 `eyJ` 前缀猜测类型。
/// 未配置任何 TMDB 凭据时保持禁用；豆瓣默认在显式配置或 TMDB 可用时启用。
/// 严格模式把非法 base URL/language/bool（含 env fallback）作为错误返回；
/// 宽容模式记录日志并回退默认值，仅用于进程启动。
fn build_scraper_config(
    raw: RawScraperSettings,
    env_lookup: &impl Fn(&str) -> Option<String>,
    mode: BuildMode,
) -> Result<ScraperConfig, String> {
    let tmdb_api_key = string_setting_from(raw.tmdb_api_key, "OMNIPILOT_TMDB_API_KEY", env_lookup);
    let tmdb_token = string_setting_from(
        raw.tmdb_bearer_token,
        "OMNIPILOT_TMDB_BEARER_TOKEN",
        env_lookup,
    );
    let tmdb_domain = string_setting_from(raw.tmdb_domain, "OMNIPILOT_TMDB_BASE_URL", env_lookup);
    let douban_domain =
        string_setting_from(raw.douban_domain, "OMNIPILOT_DOUBAN_BASE_URL", env_lookup);
    let douban_flag = tri_state_bool_setting_from(
        raw.douban_flag,
        "OMNIPILOT_DOUBAN_ENABLED",
        env_lookup,
        mode,
    )?;
    let language = resolve_language(raw.language, "OMNIPILOT_TMDB_LANGUAGE", env_lookup, mode)?;

    let tmdb_base_url =
        match normalize_base_url(tmdb_domain.as_deref(), DEFAULT_TMDB_BASE_URL, true) {
            Ok(url) => url,
            Err(error) => invalid_or_default(
                mode,
                format!("invalid tmdb.base_url: {error}"),
                DEFAULT_TMDB_BASE_URL.to_owned(),
            )?,
        };
    let explicit_douban = douban_domain.is_some();
    let douban_base_url =
        match normalize_base_url(douban_domain.as_deref(), DEFAULT_DOUBAN_BASE_URL, false) {
            Ok(url) => url,
            Err(error) => invalid_or_default(
                mode,
                format!("invalid douban.base_url: {error}"),
                DEFAULT_DOUBAN_BASE_URL.to_owned(),
            )?,
        };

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

    Ok(ScraperConfig {
        tmdb,
        douban: DoubanConfig {
            base_url: douban_base_url,
            timeout: Duration::from_secs(8),
            enabled: douban_enabled,
        },
        ..ScraperConfig::default()
    })
}

/// 重新读取设置并热替换刮削器配置（启动/兼容路径；失败只记日志）。
pub(crate) async fn load_scraper_config(state: &AppState) -> ScraperConfig {
    let env_lookup = |key: &str| std::env::var(key).ok();
    match read_raw_settings(state, None, None).await {
        Ok(raw) => {
            build_scraper_config(raw, &env_lookup, BuildMode::Lenient).unwrap_or_else(|error| {
                eprintln!("failed to build scraper settings: {error}");
                ScraperConfig::default()
            })
        }
        Err(error) => {
            eprintln!("failed to load scraper settings: {error:?}");
            build_scraper_config(RawScraperSettings::empty(), &env_lookup, BuildMode::Lenient)
                .unwrap_or_default()
        }
    }
}

/// 第一阶段：在锁内读取当前 DB 设置（传播存储读取错误）、应用本次覆盖并合并
/// env fallback，预构建并校验候选刮削器状态；失败直接返回 422 且不吞错。
pub(crate) async fn prepare_scraper_update_with_override(
    state: &AppState,
    key: &str,
    setting_override: SettingOverride,
) -> Result<PreparedScraperUpdate, ApiError> {
    let env_lookup = |key: &str| std::env::var(key).ok();
    prepare_scraper_update_with_override_and_env(state, key, setting_override, &env_lookup).await
}

/// 可注入环境变量读取的预构建入口（生产传 `std::env::var`，测试传假表）。
pub(crate) async fn prepare_scraper_update_with_override_and_env(
    state: &AppState,
    key: &str,
    setting_override: SettingOverride,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Result<PreparedScraperUpdate, ApiError> {
    let raw = read_raw_settings(state, Some(key), Some(&setting_override)).await?;
    let config = build_scraper_config(raw, env_lookup, BuildMode::Strict)
        .map_err(|error| field_error("body", "value", error))?;
    state
        .scraper
        .prepare_update(config)
        .map_err(|error| field_error("body", "value", error.to_string()))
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
    use serde_json::json;

    use super::{
        BuildMode, DEFAULT_DOUBAN_BASE_URL, DEFAULT_TMDB_BASE_URL, RawScraperSettings,
        build_scraper_config, normalize_base_url,
    };

    fn raw_with_tmdb() -> RawScraperSettings {
        let mut raw = RawScraperSettings::empty();
        raw.tmdb_api_key = Some(json!("tmdb-key"));
        raw
    }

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

    #[test]
    fn strict_mode_rejects_invalid_env_fallbacks_while_lenient_uses_defaults() {
        let tmdb_base_env = |key: &str| {
            (key == "OMNIPILOT_TMDB_BASE_URL").then(|| "ftp://invalid.example".to_owned())
        };
        let error = build_scraper_config(raw_with_tmdb(), &tmdb_base_env, BuildMode::Strict)
            .expect_err("invalid tmdb env base url must fail strict build");
        assert!(error.contains("tmdb.base_url"), "{error}");
        let lenient = build_scraper_config(raw_with_tmdb(), &tmdb_base_env, BuildMode::Lenient)
            .expect("lenient build falls back to default");
        assert_eq!(
            lenient.tmdb.expect("tmdb configured").base_url,
            DEFAULT_TMDB_BASE_URL
        );

        let douban_base_env = |key: &str| {
            (key == "OMNIPILOT_DOUBAN_BASE_URL").then(|| "ftp://invalid.example".to_owned())
        };
        let error = build_scraper_config(raw_with_tmdb(), &douban_base_env, BuildMode::Strict)
            .expect_err("invalid douban env base url must fail strict build");
        assert!(error.contains("douban.base_url"), "{error}");
        let lenient = build_scraper_config(raw_with_tmdb(), &douban_base_env, BuildMode::Lenient)
            .expect("lenient build falls back to default");
        assert_eq!(lenient.douban.base_url, DEFAULT_DOUBAN_BASE_URL);
        assert!(lenient.douban.enabled);

        let language_env =
            |key: &str| (key == "OMNIPILOT_TMDB_LANGUAGE").then(|| "bad lang!".to_owned());
        let error = build_scraper_config(raw_with_tmdb(), &language_env, BuildMode::Strict)
            .expect_err("invalid language env must fail strict build");
        assert!(error.contains("tmdb.language"), "{error}");
        let lenient = build_scraper_config(raw_with_tmdb(), &language_env, BuildMode::Lenient)
            .expect("lenient build falls back to default language");
        assert_eq!(lenient.tmdb.expect("tmdb configured").language, "zh-CN");

        let douban_flag_env =
            |key: &str| (key == "OMNIPILOT_DOUBAN_ENABLED").then(|| "maybe".to_owned());
        let error = build_scraper_config(raw_with_tmdb(), &douban_flag_env, BuildMode::Strict)
            .expect_err("invalid douban flag env must fail strict build");
        assert!(error.contains("OMNIPILOT_DOUBAN_ENABLED"), "{error}");
        let lenient = build_scraper_config(raw_with_tmdb(), &douban_flag_env, BuildMode::Lenient)
            .expect("lenient build falls back to default flag");
        assert!(lenient.douban.enabled, "tmdb fallback enables douban");
    }

    #[test]
    fn strict_mode_accepts_valid_env_and_prefers_stored_values() {
        let valid_env = |key: &str| match key {
            "OMNIPILOT_TMDB_BASE_URL" => Some("https://tmdb.example/api".to_owned()),
            "OMNIPILOT_DOUBAN_BASE_URL" => Some("https://douban.example/api".to_owned()),
            "OMNIPILOT_TMDB_LANGUAGE" => Some("en-US".to_owned()),
            "OMNIPILOT_DOUBAN_ENABLED" => Some("false".to_owned()),
            _ => None,
        };
        let config = build_scraper_config(raw_with_tmdb(), &valid_env, BuildMode::Strict)
            .expect("valid env values are accepted in strict mode");
        let tmdb = config.tmdb.expect("tmdb configured");
        assert_eq!(tmdb.base_url, "https://tmdb.example/api");
        assert_eq!(tmdb.language, "en-US");
        assert_eq!(config.douban.base_url, "https://douban.example/api");
        assert!(!config.douban.enabled);

        let invalid_env = |key: &str| {
            (key == "OMNIPILOT_TMDB_BASE_URL").then(|| "ftp://invalid.example".to_owned())
        };
        let mut raw = raw_with_tmdb();
        raw.tmdb_domain = Some(json!("https://api.themoviedb.org/3"));
        let config = build_scraper_config(raw, &invalid_env, BuildMode::Strict)
            .expect("stored value must take precedence over invalid env");
        assert_eq!(
            config.tmdb.expect("tmdb configured").base_url,
            "https://api.themoviedb.org/3"
        );
    }
}
