//! 全局限速值类型（字节/秒 + 启用标志）。

use serde::{Deserialize, Serialize};

/// 单个方向的限速值；`enabled == false` 时仍保留原始预设字节数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpeedLimit {
    /// 限速值（字节/秒；禁用时也可能非零，例如 Transmission 预设）。
    pub bytes: u64,
    /// 是否启用。
    pub enabled: bool,
}

impl SpeedLimit {
    /// 实际生效的字节/秒（禁用时为 0）。
    #[must_use]
    pub const fn effective_bytes(self) -> u64 {
        if self.enabled { self.bytes } else { 0 }
    }
}
