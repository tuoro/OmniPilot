//! OmniPilot 外部服务客户端。
//!
//! Phase 2 提供媒体元数据刮削所需的网络原语与客户端：
//! - [`SingleFlight`]：有界同键并发合并；
//! - [`CircuitBreaker`]：按数据源隔离的熔断器；
//! - [`HttpClient`]：共享 `reqwest` 客户端、4 MiB 流式响应上限与并发信号量；
//! - [`TmdbClient`] / [`DoubanClient`]：TMDB 与豆瓣元数据客户端；
//! - [`MediaScraper`]：L1（moka）→ L2（SQLite）→ SingleFlight → 数据源的
//!   多源刮削编排与 TMDB→豆瓣降级。
//!
//! Phase 3 增加站点访问核心：
//! - [`SiteControlRegistry`] / [`SiteRateLimiter`]：按站点隔离的熔断、并发与限流；
//! - [`HttpClient::site_get`]：带站点凭据头、4 MiB 上限与精确脱敏的站点 GET；
//! - [`validate_site_url`] / [`resolve_site_url`]：站点地址与页面链接安全校验；
//! - [`CookieCloudClient`] / [`decrypt_cookiecloud`]：CookieCloud 兼容解密与 Cookie 归组。

mod circuit;
mod cookiecloud;
mod douban;
mod error;
mod http;
mod json;
mod model;
mod redact;
mod scraper;
mod singleflight;
mod site_control;
pub mod site_indexer;
mod tmdb;
mod url_safety;

pub use circuit::{
    CircuitBreaker, CircuitBreakerConfig, CircuitPermit, CircuitState,
    DEFAULT_CIRCUIT_FAILURE_THRESHOLD, DEFAULT_CIRCUIT_OPEN_DURATION,
};
pub use cookiecloud::{
    CookieCloudClient, CookieCloudConfig, CookieCloudSync, decrypt_cookiecloud, decrypt_salted,
    derive_cookiecloud_key, encrypt_cookiecloud, extract_cookie_map,
};
pub use douban::{DoubanClient, DoubanConfig};
pub use error::ClientError;
pub use http::{
    DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY, HttpClient, MAX_RESPONSE_BYTES,
    ProviderKind, SiteHttpRequest, SiteHttpResponse, validate_base_url,
};
pub use model::{EpisodeInfo, MediaInfo, RecognizeContext, SearchPage, SeasonDetail, SeasonInfo};
pub use scraper::{
    DEFAULT_L1_MAX_BYTES, DEFAULT_L1_MAX_ENTRY_BYTES, MediaScraper, MediaSources, ScraperConfig,
};
pub use singleflight::{DEFAULT_SINGLE_FLIGHT_MAX_ENTRIES, SingleFlight, SingleFlightError};
pub use site_control::{
    SITE_CONTROL_MAX_CAPACITY, SiteControlRegistry, SiteControlState, SiteRateLimiter,
    SiteRateLimits,
};
pub use site_indexer::{
    MAX_TORRENTS_PER_SITE_PAGE, ParsedSitePage, ParsedTorrent, SiteIndexer, SiteTestResult,
    parse_feed_xml, parse_json_torrents, parse_nexusphp_html, parse_size_bytes,
};
pub use tmdb::{TmdbClient, TmdbConfig};
pub use url_safety::{resolve_site_url, same_origin_or_standard_upgrade, validate_site_url};
