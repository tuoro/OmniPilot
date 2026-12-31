//! OmniPilot 核心领域类型与共享契约。
//!
//! 这里只放跨 crate 复用的最小公共面：统一错误类型、应用配置、强类型媒体枚举、
//! 分页响应体与轻量有界事件总线。

mod config;
mod error;
mod events;
mod playback;
mod proxy;
mod redaction;
mod speed_limit;
mod types;

pub use config::AppConfig;
pub use error::{Error, Result};
pub use events::{Event, EventBus, OmniEvent};
pub use playback::{
    DEFAULT_PLAYBACK_SESSION_TTL, MAX_PLAYBACK_SESSIONS, PlaybackSessionSnapshot,
    PlaybackSessionTracker, is_lan_ip,
};
pub use proxy::{TRUSTED_PROXIES_ENV, TrustedProxies};
pub use redaction::{
    REDACTED, has_private_segment, is_sensitive_key, is_sensitive_text_key, normalize_key,
    redact_embedded_paths,
};
pub use speed_limit::SpeedLimit;
pub use types::{DEFAULT_PAGE, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE, MediaType, Page};
