//! OmniPilot 核心领域类型与共享契约。
//!
//! 这里只放跨 crate 复用的最小公共面：统一错误类型、应用配置、强类型媒体枚举、
//! 分页响应体与轻量有界事件总线。

mod config;
mod error;
mod events;
mod proxy;
mod types;

pub use config::AppConfig;
pub use error::{Error, Result};
pub use events::{Event, EventBus, OmniEvent};
pub use proxy::{TRUSTED_PROXIES_ENV, TrustedProxies};
pub use types::{DEFAULT_PAGE, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE, MediaType, Page};

/// 全仓统一脱敏占位符（含闭合方括号）：`[REDACTED]`。
///
/// 所有日志、Debug、错误响应与工具输出脱敏都必须引用此常量，避免历史上
/// 缺失闭合方括号的旧脱敏标记漂移导致下游 URL 扫描提前终止。
pub const REDACTED: &str = "[REDACTED]";
