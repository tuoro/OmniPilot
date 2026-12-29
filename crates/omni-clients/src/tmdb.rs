use std::sync::Arc;
use std::time::Duration;

use omni_core::MediaType;
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::circuit::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
use crate::error::ClientError;
use crate::http::{
    DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY, HttpClient, ProviderKind,
    validate_base_url,
};
use crate::json::{
    array_items, f64_value, first_string, non_empty_string, string_list, u32_value, u64_value,
    year_from_date,
};
use crate::model::{EpisodeInfo, MediaInfo, SearchPage, SeasonInfo};
use crate::redact::redacted_secret;

const SOURCE: &str = "tmdb";
const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
const DEFAULT_TMDB_LANGUAGE: &str = "zh-CN";
const DEFAULT_TMDB_TIMEOUT: Duration = Duration::from_secs(15);

/// TMDB 客户端配置。
#[derive(Clone, PartialEq, Eq)]
pub struct TmdbConfig {
    /// API 根地址（默认 `https://api.themoviedb.org/3`，尾部斜杠会被裁剪）。
    pub base_url: String,
    /// TMDB v3 API key（无 bearer token 时作为 `api_key` 查询参数发送）。
    pub api_key: Option<String>,
    /// TMDB v4 bearer token（存在时优先使用 `Authorization: Bearer` 头）。
    pub bearer_token: Option<String>,
    /// 返回语言（默认 `zh-CN`）。
    pub language: String,
    /// 单次请求超时（默认 15 秒）。
    pub timeout: Duration,
}

impl std::fmt::Debug for TmdbConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TmdbConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_secret(&self.api_key))
            .field("bearer_token", &redacted_secret(&self.bearer_token))
            .field("language", &self.language)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Default for TmdbConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_TMDB_BASE_URL.to_owned(),
            api_key: None,
            bearer_token: None,
            language: DEFAULT_TMDB_LANGUAGE.to_owned(),
            timeout: DEFAULT_TMDB_TIMEOUT,
        }
    }
}

impl TmdbConfig {
    /// 是否已提供可用的 API key 或 bearer token。
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
            || self
                .bearer_token
                .as_deref()
                .is_some_and(|token| !token.trim().is_empty())
    }
}

/// TMDB 元数据客户端（自带按数据源的熔断器与共享 HTTP 传输层）。
#[derive(Clone)]
pub struct TmdbClient {
    config: TmdbConfig,
    http: HttpClient,
    breaker: Arc<CircuitBreaker>,
}

impl TmdbClient {
    /// 使用默认并发上限创建客户端。
    pub fn new(config: TmdbConfig) -> Result<Self, ClientError> {
        let http = HttpClient::new(DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY)?;
        Self::with_http(config, http)
    }

    /// 使用共享的 [`HttpClient`] 创建客户端（刮削器在数据源间共享全局信号量）。
    pub fn with_http(config: TmdbConfig, http: HttpClient) -> Result<Self, ClientError> {
        let base_url = config.base_url.trim().trim_end_matches('/').to_owned();
        validate_base_url(&base_url)?;
        let mut config = config;
        config.base_url = base_url;
        Ok(Self {
            config,
            http,
            breaker: Arc::new(CircuitBreaker::new(CircuitBreakerConfig::default())),
        })
    }

    /// 当前熔断器状态（用于观测/测试）。
    #[must_use]
    pub fn circuit_state(&self) -> CircuitState {
        self.breaker.state()
    }

    /// 归一化后的 API 根地址（不含尾部斜杠）。
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    /// 当前凭据的不可逆域分隔指纹（16 hex），用于把 API key / bearer token 隔离进
    /// L1/L2 与 in-flight 缓存键；绝不暴露明文。
    #[must_use]
    pub(crate) fn credential_fingerprint(&self) -> String {
        credential_fingerprint(
            self.config.api_key.as_deref().unwrap_or_default(),
            self.config.bearer_token.as_deref().unwrap_or_default(),
        )
    }

    /// 当前返回语言配置。
    #[must_use]
    pub fn language(&self) -> &str {
        &self.config.language
    }

    /// 多类型搜索（TMDB `/search/multi`），过滤人物结果。
    pub async fn search_multi(&self, query: &str, page: u32) -> Result<SearchPage, ClientError> {
        let value = self
            .get(
                "/search/multi",
                &[
                    ("query", query.to_owned()),
                    ("page", page.max(1).to_string()),
                    ("include_adult", "false".to_owned()),
                ],
            )
            .await?;
        Ok(parse_search_page(&value, None))
    }

    /// 电影搜索（TMDB `/search/movie`）。
    pub async fn search_movie(&self, query: &str, page: u32) -> Result<SearchPage, ClientError> {
        let value = self
            .get(
                "/search/movie",
                &[
                    ("query", query.to_owned()),
                    ("page", page.max(1).to_string()),
                    ("include_adult", "false".to_owned()),
                ],
            )
            .await?;
        Ok(parse_search_page(&value, Some(MediaType::Movie)))
    }

    /// 剧集搜索（TMDB `/search/tv`）。
    pub async fn search_tv(&self, query: &str, page: u32) -> Result<SearchPage, ClientError> {
        let value = self
            .get(
                "/search/tv",
                &[
                    ("query", query.to_owned()),
                    ("page", page.max(1).to_string()),
                    ("include_adult", "false".to_owned()),
                ],
            )
            .await?;
        Ok(parse_search_page(&value, Some(MediaType::Tv)))
    }

    /// 电影详情（TMDB `/movie/{id}`）。
    pub async fn movie_detail(&self, id: u64) -> Result<MediaInfo, ClientError> {
        let value = self.get(&format!("/movie/{id}"), &[]).await?;
        Ok(
            media_info_from_tmdb(&value, Some(MediaType::Movie), Some(id)).unwrap_or_else(|| {
                MediaInfo {
                    media_type: MediaType::Movie,
                    tmdb_id: Some(id),
                    source: SOURCE.to_owned(),
                    ..MediaInfo::default()
                }
            }),
        )
    }

    /// 剧集详情（TMDB `/tv/{id}`）。
    pub async fn tv_detail(&self, id: u64) -> Result<MediaInfo, ClientError> {
        let value = self.get(&format!("/tv/{id}"), &[]).await?;
        Ok(
            media_info_from_tmdb(&value, Some(MediaType::Tv), Some(id)).unwrap_or_else(|| {
                MediaInfo {
                    media_type: MediaType::Tv,
                    tmdb_id: Some(id),
                    source: SOURCE.to_owned(),
                    ..MediaInfo::default()
                }
            }),
        )
    }

    /// 单季详情（TMDB `/tv/{id}/season/{season}`）。
    pub async fn tv_season_detail(&self, id: u64, season: u32) -> Result<SeasonInfo, ClientError> {
        let value = self.get(&format!("/tv/{id}/season/{season}"), &[]).await?;
        Ok(season_detail_from_tmdb(&value, season))
    }

    fn endpoint(&self, path: &str) -> Result<Url, ClientError> {
        Url::parse(&format!("{}{}", self.config.base_url, path))
            .map_err(|error| ClientError::Config(format!("invalid tmdb url: {error}")))
    }

    async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<Value, ClientError> {
        let bearer = self
            .config
            .bearer_token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty());
        let api_key = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty());
        if bearer.is_none() && api_key.is_none() {
            return Err(ClientError::Config(
                "tmdb api_key or bearer_token is required".to_owned(),
            ));
        }

        let mut url = self.endpoint(path)?;
        {
            let mut query = url.query_pairs_mut();
            let language = self.config.language.trim();
            if !language.is_empty() {
                query.append_pair("language", language);
            }
            for (key, value) in params {
                query.append_pair(key, value);
            }
            if bearer.is_none() {
                if let Some(api_key) = api_key {
                    query.append_pair("api_key", api_key);
                }
            }
        }
        let authorization = bearer.map(|token| format!("Bearer {token}"));
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(authorization) = authorization.as_deref() {
            headers.push(("Authorization", authorization));
        }

        let Some(permit) = self.breaker.try_acquire() else {
            return Err(ClientError::CircuitOpen(SOURCE.to_owned()));
        };
        let secret_values: Vec<&str> = [api_key, bearer].into_iter().flatten().collect();
        let result = self
            .http
            .get_json(
                ProviderKind::Tmdb,
                &url,
                &headers,
                self.config.timeout,
                &secret_values,
            )
            .await
            .map_err(|error| error.redact_secrets(&secret_values));
        match &result {
            Ok(_) => permit.record_success(),
            Err(error) if error.counts_as_provider_failure() => permit.record_failure(),
            Err(_) => permit.record_success(),
        }
        result
    }
}

/// 凭据指纹：`sha256("omnipilot:cred:v1:" + api_key + "\0" + bearer)[..8]` 的
/// 16 位小写十六进制表示（域分隔，避免不同字段拼接歧义）。
fn credential_fingerprint(api_key: &str, bearer: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"omnipilot:cred:v1:");
    hasher.update(api_key.as_bytes());
    hasher.update(b"\0");
    hasher.update(bearer.as_bytes());
    let digest = hasher.finalize();
    let mut tag = String::with_capacity(16);
    for byte in &digest[..8] {
        tag.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        tag.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    tag
}

fn parse_search_page(value: &Value, fixed_type: Option<MediaType>) -> SearchPage {
    let results = array_items(value.get("results"))
        .iter()
        .filter_map(|item| media_info_from_tmdb(item, fixed_type, None))
        .collect();
    SearchPage {
        page: u32_value(value.get("page")).unwrap_or(1),
        total_pages: u32_value(value.get("total_pages")).unwrap_or(0),
        total_results: u32_value(value.get("total_results")).unwrap_or(0),
        results,
    }
}

fn media_info_from_tmdb(
    value: &Value,
    fixed_type: Option<MediaType>,
    fallback_id: Option<u64>,
) -> Option<MediaInfo> {
    let media_type = match fixed_type {
        Some(fixed) => fixed,
        None => match MediaType::parse_input(
            non_empty_string(value.get("media_type"))
                .as_deref()
                .unwrap_or_default(),
        ) {
            Some(MediaType::Movie) => MediaType::Movie,
            Some(MediaType::Tv) => MediaType::Tv,
            _ => return None,
        },
    };

    let title = first_string(value, &["title", "name", "original_title", "original_name"])
        .unwrap_or_default();
    let original_title = first_string(value, &["original_title", "original_name"]);
    let year = year_from_date(value.get("release_date"))
        .or_else(|| year_from_date(value.get("first_air_date")));
    let seasons = array_items(value.get("seasons"))
        .iter()
        .map(season_info_from_tmdb)
        .collect();
    let runtime = u32_value(value.get("runtime"))
        .or_else(|| u32_value(array_items(value.get("episode_run_time")).first()));
    let imdb_id = non_empty_string(value.get("imdb_id"))
        .or_else(|| non_empty_string(value.pointer("/external_ids/imdb_id")));

    Some(MediaInfo {
        media_type,
        title,
        original_title,
        year,
        tmdb_id: u64_value(value.get("id")).or(fallback_id),
        douban_id: None,
        imdb_id,
        overview: non_empty_string(value.get("overview")),
        poster_path: non_empty_string(value.get("poster_path")),
        backdrop_path: non_empty_string(value.get("backdrop_path")),
        vote_average: f64_value(value.get("vote_average")),
        number_of_seasons: u32_value(value.get("number_of_seasons")),
        number_of_episodes: u32_value(value.get("number_of_episodes")),
        seasons,
        source: SOURCE.to_owned(),
        genres: string_list(value.get("genres")),
        runtime,
        status: non_empty_string(value.get("status")),
        tagline: non_empty_string(value.get("tagline")),
    })
}

fn season_info_from_tmdb(value: &Value) -> SeasonInfo {
    SeasonInfo {
        air_date: non_empty_string(value.get("air_date")),
        episode_count: u32_value(value.get("episode_count")),
        name: non_empty_string(value.get("name")).unwrap_or_default(),
        overview: non_empty_string(value.get("overview")),
        poster_path: non_empty_string(value.get("poster_path")),
        season_number: u32_value(value.get("season_number")).unwrap_or(0),
        vote_average: f64_value(value.get("vote_average")),
        id: u64_value(value.get("id")),
        episodes: array_items(value.get("episodes"))
            .iter()
            .map(episode_info_from_tmdb)
            .collect(),
    }
}

fn episode_info_from_tmdb(value: &Value) -> EpisodeInfo {
    EpisodeInfo {
        id: u64_value(value.get("id")),
        air_date: non_empty_string(value.get("air_date")),
        episode_number: u32_value(value.get("episode_number")),
        episode_type: non_empty_string(value.get("episode_type")),
        name: non_empty_string(value.get("name")).unwrap_or_default(),
        overview: non_empty_string(value.get("overview")),
        runtime: u32_value(value.get("runtime")),
        season_number: u32_value(value.get("season_number")),
        still_path: non_empty_string(value.get("still_path")),
        vote_average: f64_value(value.get("vote_average")),
    }
}

fn season_detail_from_tmdb(value: &Value, fallback_season: u32) -> SeasonInfo {
    let mut info = season_info_from_tmdb(value);
    if u32_value(value.get("season_number")).is_none() {
        info.season_number = fallback_season;
    }
    info
}

#[cfg(test)]
mod tests {
    use omni_core::MediaType;
    use serde_json::json;

    use super::{media_info_from_tmdb, parse_search_page, season_detail_from_tmdb};

    #[test]
    fn search_multi_filters_people_and_maps_fields() {
        let value = json!({
            "page": 2,
            "total_pages": 3,
            "total_results": 42,
            "results": [
                {
                    "media_type": "movie",
                    "id": 550,
                    "title": "搏击俱乐部",
                    "original_title": "Fight Club",
                    "release_date": "1999-10-15",
                    "vote_average": 8.4,
                    "overview": "简介",
                    "poster_path": "/poster.jpg",
                    "backdrop_path": "/backdrop.jpg"
                },
                {
                    "media_type": "tv",
                    "id": 1396,
                    "name": "绝命毒师",
                    "original_name": "Breaking Bad",
                    "first_air_date": "2008-01-20",
                    "vote_average": 9.2
                },
                {"media_type": "person", "id": 287, "name": "Brad Pitt"},
                null,
                "garbage"
            ]
        });
        let page = parse_search_page(&value, None);
        assert_eq!(page.page, 2);
        assert_eq!(page.total_pages, 3);
        assert_eq!(page.total_results, 42);
        assert_eq!(page.results.len(), 2);

        let movie = &page.results[0];
        assert_eq!(movie.media_type, MediaType::Movie);
        assert_eq!(movie.title, "搏击俱乐部");
        assert_eq!(movie.original_title.as_deref(), Some("Fight Club"));
        assert_eq!(movie.year.as_deref(), Some("1999"));
        assert_eq!(movie.tmdb_id, Some(550));
        assert_eq!(movie.vote_average, Some(8.4));
        assert_eq!(movie.source, "tmdb");
        assert_eq!(movie.overview.as_deref(), Some("简介"));
        assert_eq!(movie.poster_path.as_deref(), Some("/poster.jpg"));
        assert_eq!(movie.backdrop_path.as_deref(), Some("/backdrop.jpg"));

        let tv = &page.results[1];
        assert_eq!(tv.media_type, MediaType::Tv);
        assert_eq!(tv.title, "绝命毒师");
        assert_eq!(tv.year.as_deref(), Some("2008"));
        assert_eq!(tv.tmdb_id, Some(1396));
    }

    #[test]
    fn search_page_tolerates_missing_and_null_fields() {
        let value = json!({"page": null, "results": null, "total_pages": "oops"});
        let page = parse_search_page(&value, None);
        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 0);
        assert_eq!(page.total_results, 0);
        assert!(page.results.is_empty());
    }

    #[test]
    fn movie_detail_maps_optional_fields() {
        let value = json!({
            "id": 550,
            "title": "搏击俱乐部",
            "original_title": "Fight Club",
            "release_date": "1999-10-15",
            "overview": "A ticking-time-bomb insomniac.",
            "poster_path": "/p.jpg",
            "backdrop_path": "/b.jpg",
            "vote_average": 8.4,
            "runtime": 139,
            "status": "Released",
            "tagline": "Mischief. Mayhem. Soap.",
            "imdb_id": "tt0137523",
            "genres": [{"id": 18, "name": "剧情"}, {"id": 53, "name": "惊悚"}]
        });
        let info = media_info_from_tmdb(&value, Some(MediaType::Movie), None).expect("movie maps");
        assert_eq!(info.media_type, MediaType::Movie);
        assert_eq!(info.runtime, Some(139));
        assert_eq!(info.genres, ["剧情", "惊悚"]);
        assert_eq!(info.status.as_deref(), Some("Released"));
        assert_eq!(info.tagline.as_deref(), Some("Mischief. Mayhem. Soap."));
        assert_eq!(info.imdb_id.as_deref(), Some("tt0137523"));
        assert_eq!(info.tmdb_id, Some(550));
    }

    #[test]
    fn tv_detail_maps_seasons_and_counts() {
        let value = json!({
            "id": 1396,
            "name": "绝命毒师",
            "original_name": "Breaking Bad",
            "first_air_date": "2008-01-20",
            "vote_average": 9.2,
            "number_of_seasons": 5,
            "number_of_episodes": 62,
            "episode_run_time": [47],
            "seasons": [
                {
                    "air_date": "2008-01-20",
                    "episode_count": 7,
                    "name": "第 1 季",
                    "overview": "第一季",
                    "poster_path": "/s1.jpg",
                    "season_number": 1,
                    "vote_average": 8.8,
                    "id": 3572
                },
                {"name": "Specials", "season_number": 0, "episode_count": null}
            ]
        });
        let info = media_info_from_tmdb(&value, Some(MediaType::Tv), Some(1396)).expect("tv maps");
        assert_eq!(info.media_type, MediaType::Tv);
        assert_eq!(info.number_of_seasons, Some(5));
        assert_eq!(info.number_of_episodes, Some(62));
        assert_eq!(info.runtime, Some(47));
        assert_eq!(info.seasons.len(), 2);
        let first = &info.seasons[0];
        assert_eq!(first.name, "第 1 季");
        assert_eq!(first.season_number, 1);
        assert_eq!(first.episode_count, Some(7));
        assert_eq!(first.id, Some(3572));
        assert_eq!(first.air_date.as_deref(), Some("2008-01-20"));
        assert_eq!(first.vote_average, Some(8.8));
        assert!(first.episodes.is_empty());
        assert_eq!(info.seasons[1].season_number, 0);
        assert_eq!(info.seasons[1].episode_count, None);
    }

    #[test]
    fn season_detail_maps_episodes() {
        let value = json!({
            "id": 3572,
            "air_date": "2008-01-20",
            "name": "第 1 季",
            "overview": "第一季",
            "poster_path": "/s1.jpg",
            "season_number": 1,
            "vote_average": 8.8,
            "episodes": [
                {
                    "id": 62085,
                    "air_date": "2008-01-20",
                    "episode_number": 1,
                    "episode_type": "standard",
                    "name": "试播集",
                    "overview": "简介",
                    "runtime": 58,
                    "season_number": 1,
                    "still_path": "/still.jpg",
                    "vote_average": 8.9
                },
                {"name": "缺失字段的集"}
            ]
        });
        let detail = season_detail_from_tmdb(&value, 1);
        assert_eq!(detail.id, Some(3572));
        assert_eq!(detail.season_number, 1);
        assert_eq!(detail.episodes.len(), 2);
        let first = &detail.episodes[0];
        assert_eq!(first.id, Some(62085));
        assert_eq!(first.episode_number, Some(1));
        assert_eq!(first.episode_type.as_deref(), Some("standard"));
        assert_eq!(first.name, "试播集");
        assert_eq!(first.runtime, Some(58));
        assert_eq!(first.still_path.as_deref(), Some("/still.jpg"));
        assert_eq!(first.vote_average, Some(8.9));
        assert_eq!(detail.episodes[1].episode_number, None);
        assert_eq!(detail.episodes[1].name, "缺失字段的集");
    }
}
