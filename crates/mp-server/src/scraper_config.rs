use std::time::Duration;

use mp_clients::{DoubanConfig, ScraperConfig, TmdbConfig};
use serde_json::Value;

use crate::state::{AppState, get_config_cached};

const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
const DEFAULT_DOUBAN_BASE_URL: &str = "https://frodo.douban.com/api/v2";

fn env_first(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

async fn config_string(state: &AppState, key: &str) -> Option<String> {
    match get_config_cached(state, key).await {
        Ok(Some(Value::String(value))) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Ok(Some(Value::Number(value))) => Some(value.to_string()),
        Ok(_) | Err(_) => None,
    }
}

async fn setting_or_env(state: &AppState, key: &str, env_keys: &[&str]) -> Option<String> {
    match config_string(state, key).await {
        Some(value) => Some(value),
        None => env_first(env_keys),
    }
}

fn normalize_base_url(raw: Option<String>, default: &str, append_v3_for_tmdb: bool) -> String {
    let value = raw.unwrap_or_else(|| default.to_owned());
    let trimmed = value.trim().trim_end_matches('/').to_owned();
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed
    } else {
        format!("https://{trimmed}")
    };
    if append_v3_for_tmdb && with_scheme == "https://api.themoviedb.org" {
        format!("{with_scheme}/3")
    } else {
        with_scheme
    }
}

/// Resolve scraper settings from cached `systemconfig` values with `OMNIPILOT_*`/legacy
/// environment variable fallbacks.
pub(crate) async fn load_scraper_config(state: &AppState) -> ScraperConfig {
    let tmdb_api_key = setting_or_env(
        state,
        "TMDB_API_KEY",
        &["OMNIPILOT_TMDB_API_KEY", "TMDB_API_KEY"],
    )
    .await;
    let tmdb_token = setting_or_env(
        state,
        "TMDB_API_TOKEN",
        &[
            "OMNIPILOT_TMDB_API_TOKEN",
            "OMNIPILOT_TMDB_BEARER_TOKEN",
            "TMDB_API_TOKEN",
        ],
    )
    .await;
    let tmdb_domain = setting_or_env(
        state,
        "TMDB_API_DOMAIN",
        &["OMNIPILOT_TMDB_API_DOMAIN", "TMDB_API_DOMAIN"],
    )
    .await;
    let douban_domain = setting_or_env(
        state,
        "DOUBAN_API_DOMAIN",
        &["OMNIPILOT_DOUBAN_API_DOMAIN", "DOUBAN_API_DOMAIN"],
    )
    .await;
    let language = setting_or_env(
        state,
        "TMDB_LANGUAGE",
        &["OMNIPILOT_TMDB_LANGUAGE", "TMDB_LANGUAGE"],
    )
    .await
    .unwrap_or_else(|| "zh-CN".to_owned());

    let explicit_douban = douban_domain.is_some();
    let tmdb_base_url = normalize_base_url(tmdb_domain, DEFAULT_TMDB_BASE_URL, true);
    let douban_base_url = normalize_base_url(douban_domain, DEFAULT_DOUBAN_BASE_URL, false);
    let douban_enabled_flag = setting_or_env(
        state,
        "DOUBAN_ENABLED",
        &["OMNIPILOT_DOUBAN_ENABLED", "DOUBAN_ENABLED"],
    )
    .await
    .is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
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
    ScraperConfig {
        tmdb,
        douban: DoubanConfig {
            base_url: douban_base_url,
            timeout: Duration::from_secs(8),
            enabled: explicit_douban || tmdb_configured || douban_enabled_flag,
        },
        ..ScraperConfig::default()
    }
}

/// Re-read cached settings and atomically swap the scraper configuration.
pub(crate) async fn reload_scraper_config(state: &AppState) {
    let config = load_scraper_config(state).await;
    state.scraper.update_config(config);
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
