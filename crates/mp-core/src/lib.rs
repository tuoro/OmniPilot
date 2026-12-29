//! OmniPilot 核心领域类型与共享契约。
//!
//! 这里只放跨 crate 复用的最小公共面：统一错误类型、应用配置、领域枚举、
//! 统一响应壳与轻量有界事件总线。具体业务能力由各功能 crate 提供。

mod config;
mod error;
mod events;
mod response;
mod types;

pub use config::AppConfig;
pub use error::{Error, Result};
pub use events::{Event, EventBus};
pub use response::{ApiResponse, ValidationIssue};
pub use types::{ChainEventType, EventType, MediaType};
