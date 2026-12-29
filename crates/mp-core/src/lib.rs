//! OmniPilot 核心领域类型与共享契约。
//!
//! 这里只放跨 crate 复用的最小公共面：统一错误类型、应用配置与领域枚举。
//! 具体业务能力由各功能 crate 提供。
//! 同步链式事件枚举 `ChainEventType` 将在 Phase 1/2 随事件总线一并落地。

mod config;
mod error;
mod types;

pub use config::AppConfig;
pub use error::{Error, Result};
pub use types::{EventType, MediaType};
