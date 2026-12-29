use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::circuit::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
use crate::error::ClientError;
use crate::http::{
    DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY, HttpClient, ProviderKind,
    validate_base_url,
};
use crate::json::{
    array_items, f64_value, first_string, image_url, non_empty_string, string_list, u32_value,
    u64_value, year_from_date,
};
use crate::model::{MediaInfo, SearchPage, SeasonInfo};

const SOURCE: &str = "douban";
const TYPE_MOVIE: &str = "电影";
const TYPE_TV: &str = "电视剧";
const DEFAULT_DOUBAN_BASE_URL: &str = "https://frodo.douban.com/api/v2";
const DEFAULT_DOUBAN_TIMEOUT: Duration = Duration::from_secs(15);
const DOUBAN_USER_AGENT: &str = "MicroMessenger/8.0.49.2600(0x28003133) WeChat/arm64 Weixin NetType/WIFI Language/zh_CN ABI/arm64";
const DOUBAN_REFERER: &str = "https://servicewechat.com/wx2f9b06c1de3b4767/0/page-frame.html";

/// 豆瓣客户端配置。
#[derive(Clone, PartialEq, Eq)]
pub struct DoubanConfig {
    /// API 根地址（默认 `https://frodo.douban.com/api/v2`，尾部斜杠会被裁剪）。
    pub base_url: String,
    /// 单次请求超时（默认 15 秒）。
    pub timeout: Duration,
    /// 是否启用豆瓣数据源（默认 `false`，即默认全部数据源关闭）。关闭后
    /// 刮削器不会访问豆瓣网络。
    pub enabled: bool,
}

impl std::fmt::Debug for DoubanConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DoubanConfig")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl Default for DoubanConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_DOUBAN_BASE_URL.to_owned(),
            timeout: DEFAULT_DOUBAN_TIMEOUT,
            enabled: false,
        }
    }
}

/// 豆瓣元数据客户端（自带按数据源的熔断器与共享 HTTP 传输层）。
#[derive(Clone)]
pub struct DoubanClient {
    config: DoubanConfig,
    http: HttpClient,
    breaker: Arc<CircuitBreaker>,
}

impl DoubanClient {
    /// 使用默认并发上限创建客户端。
    pub fn new(config: DoubanConfig) -> Result<Self, ClientError> {
        let http = HttpClient::new(DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY)?;
        Self::with_http(config, http)
    }

    /// 使用共享的 [`HttpClient`] 创建客户端（刮削器在数据源间共享全局信号量）。
    pub fn with_http(config: DoubanConfig, http: HttpClient) -> Result<Self, ClientError> {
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

    /// 是否启用。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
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

    /// 电影/剧集搜索（豆瓣 `/search/movie`），`start` 从 0 开始。
    pub async fn search_movie(
        &self,
        query: &str,
        start: u32,
        count: u32,
    ) -> Result<SearchPage, ClientError> {
        let count = count.max(1);
        let value = self
            .get(
                "/search/movie",
                &[
                    ("q", query.to_owned()),
                    ("start", start.to_string()),
                    ("count", count.to_string()),
                ],
            )
            .await?;
        Ok(parse_search_page(&value, start, count))
    }

    /// 电影详情（豆瓣 `/movie/{id}`）。
    pub async fn movie_detail(&self, id: &str) -> Result<MediaInfo, ClientError> {
        let id = validate_douban_id(id)?;
        let value = self.get(&format!("/movie/{id}"), &[]).await?;
        Ok(
            media_info_from_douban(&value, Some(TYPE_MOVIE), Some(id)).unwrap_or_else(|| {
                MediaInfo {
                    media_type: TYPE_MOVIE.to_owned(),
                    douban_id: Some(id.to_owned()),
                    source: SOURCE.to_owned(),
                    ..MediaInfo::default()
                }
            }),
        )
    }

    /// 剧集详情（豆瓣 `/tv/{id}`）。
    pub async fn tv_detail(&self, id: &str) -> Result<MediaInfo, ClientError> {
        let id = validate_douban_id(id)?;
        let value = self.get(&format!("/tv/{id}"), &[]).await?;
        Ok(
            media_info_from_douban(&value, Some(TYPE_TV), Some(id)).unwrap_or_else(|| MediaInfo {
                media_type: TYPE_TV.to_owned(),
                douban_id: Some(id.to_owned()),
                source: SOURCE.to_owned(),
                ..MediaInfo::default()
            }),
        )
    }

    /// 按类型提示取详情；`电视剧` / `tv` 优先 `/tv/{id}`，否则优先 `/movie/{id}`。
    ///
    /// 首选接口返回 404 或空结果（无标题）时回退到另一种类型；其他错误直接返回。
    pub async fn detail(
        &self,
        id: &str,
        type_name: Option<&str>,
    ) -> Result<MediaInfo, ClientError> {
        let id = validate_douban_id(id)?;
        let prefer_tv = is_tv_type_hint(type_name);
        let primary = self.detail_as(id, prefer_tv).await;
        match primary {
            Ok(info) if !is_empty(&info) => Ok(info),
            Ok(empty) => match self.detail_as(id, !prefer_tv).await {
                Ok(info) if !is_empty(&info) => Ok(info),
                Ok(_) => Ok(empty),
                Err(error) if error.is_not_found() => Ok(empty),
                Err(error) => Err(error),
            },
            Err(error) if error.is_not_found() => match self.detail_as(id, !prefer_tv).await {
                Ok(info) => Ok(info),
                Err(fallback_error) if fallback_error.is_not_found() => Err(error),
                Err(fallback_error) => Err(fallback_error),
            },
            Err(error) => Err(error),
        }
    }

    async fn detail_as(&self, id: &str, tv: bool) -> Result<MediaInfo, ClientError> {
        if tv {
            self.tv_detail(id).await
        } else {
            self.movie_detail(id).await
        }
    }

    fn endpoint(&self, path: &str) -> Result<Url, ClientError> {
        Url::parse(&format!("{}{}", self.config.base_url, path))
            .map_err(|error| ClientError::Config(format!("invalid douban url: {error}")))
    }

    async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<Value, ClientError> {
        if !self.config.enabled {
            return Err(ClientError::Config("douban client is disabled".to_owned()));
        }
        let mut url = self.endpoint(path)?;
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in params {
                query.append_pair(key, value);
            }
        }
        let headers = [
            ("User-Agent", DOUBAN_USER_AGENT),
            ("Referer", DOUBAN_REFERER),
        ];

        let Some(permit) = self.breaker.try_acquire() else {
            return Err(ClientError::CircuitOpen(SOURCE.to_owned()));
        };
        let result = self
            .http
            .get_json(ProviderKind::Douban, &url, &headers, self.config.timeout)
            .await;
        match &result {
            Ok(_) => permit.record_success(),
            Err(error) if error.counts_as_provider_failure() => permit.record_failure(),
            Err(_) => permit.record_success(),
        }
        result
    }
}

/// 校验豆瓣 ID：裁剪空白后必须是非空纯 ASCII 数字（防止路径穿越/注入）。
pub(crate) fn validate_douban_id(id: &str) -> Result<&str, ClientError> {
    let id = id.trim();
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ClientError::Config(
            "douban id must be non-empty ASCII digits".to_owned(),
        ));
    }
    Ok(id)
}

fn is_empty(info: &MediaInfo) -> bool {
    info.title.trim().is_empty()
}

/// 类型提示是否为电视剧（`电视剧` / `tv` / `series`）。
pub(crate) fn is_tv_type_hint(type_name: Option<&str>) -> bool {
    matches!(
        type_name
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("电视剧" | "tv" | "series" | "剧集")
    )
}

fn parse_search_page(value: &Value, start: u32, count: u32) -> SearchPage {
    let count = count.max(1);
    let results: Vec<MediaInfo> = extract_search_items(value)
        .iter()
        .filter_map(|item| media_info_from_douban(item, None, None))
        .collect();
    let total = u32_value(value.get("total")).or_else(|| u32_value(value.get("total_results")));
    let page = u32_value(value.get("page")).unwrap_or_else(|| start / count + 1);
    let total_pages = u32_value(value.get("total_pages"))
        .or_else(|| total.map(|total| total.div_ceil(count)))
        .unwrap_or_else(|| u32::from(!results.is_empty()));
    SearchPage {
        page,
        total_pages,
        total_results: total.unwrap_or(results.len() as u32),
        results,
    }
}

fn extract_search_items(value: &Value) -> Vec<&Value> {
    for key in ["subjects", "items"] {
        if let Some(items) = value.get(key).and_then(Value::as_array) {
            return items.iter().collect();
        }
    }
    match value.get("data") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(Value::Object(object)) => {
            for key in ["subjects", "items", "list"] {
                if let Some(items) = object.get(key).and_then(Value::as_array) {
                    return items.iter().collect();
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn media_info_from_douban(
    item: &Value,
    fixed_type: Option<&str>,
    fallback_id: Option<&str>,
) -> Option<MediaInfo> {
    if !item.is_object() {
        return None;
    }
    let media_type = match fixed_type {
        Some(fixed) => fixed.to_owned(),
        None => {
            let raw = non_empty_string(item.get("type")).unwrap_or_default();
            if matches!(
                raw.to_ascii_lowercase().as_str(),
                "tv" | "series" | "电视剧"
            ) {
                TYPE_TV.to_owned()
            } else {
                TYPE_MOVIE.to_owned()
            }
        }
    };

    let title = first_string(item, &["title", "name"]).unwrap_or_default();
    let en_title = first_string(item, &["original_title", "original_name"]);
    let year = non_empty_string(item.get("year"))
        .or_else(|| year_from_date(item.get("release_date")))
        .or_else(|| year_from_date(item.get("pubdate")))
        .or_else(|| year_from_card_subtitle(item.get("card_subtitle")));
    let seasons = array_items(item.get("seasons"))
        .iter()
        .map(season_info_from_douban)
        .collect();

    Some(MediaInfo {
        media_type,
        title,
        en_title: en_title.clone(),
        year,
        tmdb_id: None,
        douban_id: non_empty_string(item.get("id")).or_else(|| fallback_id.map(str::to_owned)),
        imdb_id: non_empty_string(item.get("imdb_id")),
        overview: first_string(item, &["intro", "overview", "description", "short_comment"]),
        poster_path: poster_path(item),
        backdrop_path: backdrop_path(item),
        vote_average: rating_value(item),
        number_of_seasons: u32_value(item.get("seasons_count")),
        number_of_episodes: u32_value(item.get("episodes_count"))
            .or_else(|| u32_value(item.get("episode_count"))),
        seasons,
        source: SOURCE.to_owned(),
        genres: string_list(item.get("genres")),
        runtime: runtime_minutes(item),
        status: non_empty_string(item.get("status")),
        tagline: non_empty_string(item.get("tagline")),
        media_source: None,
        media_id: None,
        original_title: en_title,
    })
}

fn season_info_from_douban(item: &Value) -> SeasonInfo {
    SeasonInfo {
        air_date: non_empty_string(item.get("air_date"))
            .or_else(|| non_empty_string(item.get("pubdate"))),
        episode_count: u32_value(item.get("episodes_count"))
            .or_else(|| u32_value(item.get("episode_count"))),
        name: first_string(item, &["name", "title"]).unwrap_or_default(),
        overview: first_string(item, &["intro", "overview"]),
        poster_path: poster_path(item),
        season_number: u32_value(item.get("season_number"))
            .or_else(|| u32_value(item.get("season")))
            .unwrap_or(0),
        vote_average: rating_value(item),
        id: u64_value(item.get("id")),
        episodes: Vec::new(),
    }
}

fn rating_value(item: &Value) -> Option<f64> {
    f64_value(item.pointer("/rating/average"))
        .or_else(|| f64_value(item.pointer("/rating/value")))
        .or_else(|| f64_value(item.get("rating")))
        .or_else(|| f64_value(item.get("vote_average")))
}

fn poster_path(item: &Value) -> Option<String> {
    image_url(item.pointer("/images/large"))
        .or_else(|| image_url(item.pointer("/images/medium")))
        .or_else(|| image_url(item.pointer("/images/small")))
        .or_else(|| image_url(item.get("images")))
        .or_else(|| image_url(item.get("pic")))
        .or_else(|| image_url(item.get("cover")))
}

fn backdrop_path(item: &Value) -> Option<String> {
    image_url(item.get("cover"))
        .or_else(|| image_url(item.get("backdrop")))
        .or_else(|| image_url(item.get("backdrop_path")))
}

fn year_from_card_subtitle(value: Option<&Value>) -> Option<String> {
    let text = non_empty_string(value)?;
    let first_segment = text.split('/').next()?.trim();
    let candidate = first_segment.get(..4)?;
    candidate
        .chars()
        .all(|character| character.is_ascii_digit())
        .then(|| candidate.to_owned())
}

fn runtime_minutes(item: &Value) -> Option<u32> {
    for key in ["duration", "runtime"] {
        let parsed = match item.get(key) {
            Some(Value::Number(number)) => {
                number.as_u64().and_then(|value| u32::try_from(value).ok())
            }
            Some(Value::String(text)) => {
                let digits: String = text
                    .trim()
                    .chars()
                    .take_while(|character| character.is_ascii_digit())
                    .collect();
                digits.parse::<u32>().ok()
            }
            _ => None,
        };
        if parsed.is_some() {
            return parsed;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::media_info_from_douban;
    use super::parse_search_page;

    #[test]
    fn search_parses_subjects_with_dirty_fields() {
        let value = json!({
            "start": 0,
            "count": 2,
            "total": 10,
            "subjects": [
                {
                    "id": 1292052,
                    "title": "肖申克的救赎",
                    "original_title": "The Shawshank Redemption",
                    "year": "1994",
                    "rating": {"average": 9.7, "value": 9.7},
                    "images": {"large": "https://img/large.jpg", "medium": "https://img/medium.jpg"},
                    "uri": "douban://m/1292052",
                    "card_subtitle": "1994 / 美国 / 剧情 犯罪"
                },
                "not-an-object",
                null,
                {
                    "id": "42",
                    "name": "无间道",
                    "pubdate": "2002-12-12",
                    "rating": {"value": "9.3"},
                    "pic": {"normal": "https://img/n.jpg", "large": "https://img/l.jpg"},
                    "cover": {"url": "https://img/cover.jpg"},
                    "type": "movie",
                    "episodes_count": null
                }
            ]
        });
        let page = parse_search_page(&value, 0, 2);
        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 5);
        assert_eq!(page.total_results, 10);
        assert_eq!(page.results.len(), 2);

        let first = &page.results[0];
        assert_eq!(first.media_type, "电影");
        assert_eq!(first.title, "肖申克的救赎");
        assert_eq!(first.en_title.as_deref(), Some("The Shawshank Redemption"));
        assert_eq!(
            first.original_title.as_deref(),
            Some("The Shawshank Redemption")
        );
        assert_eq!(first.year.as_deref(), Some("1994"));
        assert_eq!(first.douban_id.as_deref(), Some("1292052"));
        assert_eq!(first.vote_average, Some(9.7));
        assert_eq!(first.poster_path.as_deref(), Some("https://img/large.jpg"));
        assert_eq!(first.backdrop_path.as_deref(), None);
        assert_eq!(first.source, "douban");

        let second = &page.results[1];
        assert_eq!(second.douban_id.as_deref(), Some("42"));
        assert_eq!(second.title, "无间道");
        assert_eq!(second.year.as_deref(), Some("2002"));
        assert_eq!(second.vote_average, Some(9.3));
        assert_eq!(second.poster_path.as_deref(), Some("https://img/l.jpg"));
        assert_eq!(
            second.backdrop_path.as_deref(),
            Some("https://img/cover.jpg")
        );
    }

    #[test]
    fn search_accepts_items_and_data_arrays() {
        let items = json!({"items": [{"id": 1, "title": "A"}]});
        assert_eq!(parse_search_page(&items, 0, 20).results.len(), 1);
        let data_array = json!({"data": [{"id": 2, "title": "B"}]});
        assert_eq!(parse_search_page(&data_array, 0, 20).results.len(), 1);
        let data_object = json!({"data": {"items": [{"id": 3, "title": "C"}]}});
        assert_eq!(parse_search_page(&data_object, 0, 20).results.len(), 1);
        let empty = json!({"subjects": null, "items": null, "data": "dirty"});
        let page = parse_search_page(&empty, 20, 20);
        assert!(page.results.is_empty());
        assert_eq!(page.page, 2);
        assert_eq!(page.total_pages, 0);
        assert_eq!(page.total_results, 0);
    }

    #[test]
    fn detail_maps_tv_fields_and_dirty_values() {
        let value = json!({
            "id": "12345",
            "title": "某剧",
            "original_title": "Some Show",
            "year": 2024,
            "intro": "剧情简介",
            "rating": {"value": 8.5},
            "episodes_count": "12",
            "seasons_count": 2,
            "genres": ["剧情", {"name": "悬疑"}],
            "duration": "45分钟",
            "cover": {"url": "https://img/cover.jpg"},
            "pic": {"large": "https://img/pic.jpg"},
            "seasons": [
                {"id": 1, "name": "第一季", "season_number": 1, "episodes_count": 6, "rating": {"value": 8.1}}
            ],
            "type": "tv",
            "status": "Returning Series"
        });
        let info =
            media_info_from_douban(&value, Some("电视剧"), Some("12345")).expect("detail maps");
        assert_eq!(info.media_type, "电视剧");
        assert_eq!(info.title, "某剧");
        assert_eq!(info.en_title.as_deref(), Some("Some Show"));
        assert_eq!(info.year.as_deref(), Some("2024"));
        assert_eq!(info.overview.as_deref(), Some("剧情简介"));
        assert_eq!(info.vote_average, Some(8.5));
        assert_eq!(info.number_of_episodes, Some(12));
        assert_eq!(info.number_of_seasons, Some(2));
        assert_eq!(info.genres, ["剧情", "悬疑"]);
        assert_eq!(info.runtime, Some(45));
        assert_eq!(info.poster_path.as_deref(), Some("https://img/pic.jpg"));
        assert_eq!(info.backdrop_path.as_deref(), Some("https://img/cover.jpg"));
        assert_eq!(info.seasons.len(), 1);
        assert_eq!(info.seasons[0].name, "第一季");
        assert_eq!(info.seasons[0].episode_count, Some(6));
        assert_eq!(info.seasons[0].vote_average, Some(8.1));
        assert_eq!(info.status.as_deref(), Some("Returning Series"));
        assert_eq!(info.douban_id.as_deref(), Some("12345"));
        assert_eq!(info.source, "douban");
    }

    #[test]
    fn detail_tolerates_missing_and_wrong_typed_fields() {
        let value = json!({"id": null, "title": null, "rating": [], "images": [], "year": {}});
        let info = media_info_from_douban(&value, Some("电影"), Some("99")).expect("maps sparse");
        assert_eq!(info.title, "");
        assert_eq!(info.douban_id.as_deref(), Some("99"));
        assert_eq!(info.vote_average, None);
        assert_eq!(info.year, None);
        assert_eq!(info.poster_path, None);
    }

    #[test]
    fn card_subtitle_supplies_year_fallback() {
        let value = json!({"id": 7, "title": "T", "card_subtitle": "2001 / 美国 / 剧情"});
        let info = media_info_from_douban(&value, None, None).expect("maps");
        assert_eq!(info.year.as_deref(), Some("2001"));
        assert_eq!(info.media_type, "电影");
    }
}
