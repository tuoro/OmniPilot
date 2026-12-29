//! OmniPilot 外部服务客户端。
//!
//! Phase 2 提供媒体元数据刮削所需的网络原语与客户端：
//! - [`SingleFlight`]：有界同键并发合并；
//! - [`CircuitBreaker`]：按数据源隔离的熔断器；
//! - [`HttpClient`]：共享 `reqwest` 客户端、4 MiB 流式响应上限与并发信号量；
//! - [`TmdbClient`] / [`DoubanClient`]：TMDB 与豆瓣元数据客户端；
//! - [`MediaScraper`]：L1（moka）→ L2（SQLite）→ SingleFlight → 数据源的
//!   多源刮削编排与 TMDB→豆瓣降级。

mod circuit;
mod douban;
mod error;
mod http;
mod json;
mod model;
mod redact;
mod scraper;
mod singleflight;
mod tmdb;

pub use circuit::{
    CircuitBreaker, CircuitBreakerConfig, CircuitPermit, CircuitState,
    DEFAULT_CIRCUIT_FAILURE_THRESHOLD, DEFAULT_CIRCUIT_OPEN_DURATION,
};
pub use douban::{DoubanClient, DoubanConfig};
pub use error::ClientError;
pub use http::{
    DEFAULT_GLOBAL_CONCURRENCY, DEFAULT_PER_SOURCE_CONCURRENCY, HttpClient, MAX_RESPONSE_BYTES,
    ProviderKind, validate_base_url,
};
pub use model::{EpisodeInfo, MediaInfo, RecognizeContext, SearchPage, SeasonDetail, SeasonInfo};
pub use scraper::{
    DEFAULT_L1_MAX_BYTES, DEFAULT_L1_MAX_ENTRY_BYTES, MediaScraper, MediaSources, ScraperConfig,
};
pub use singleflight::{DEFAULT_SINGLE_FLIGHT_MAX_ENTRIES, SingleFlight, SingleFlightError};
pub use tmdb::{TmdbClient, TmdbConfig};
