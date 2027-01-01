//! 全局限速值类型（字节/秒 + 启用标志）。

use serde::{Deserialize, Serialize};

/// 单个方向的限速值；`enabled == false` 时仍保留原始预设字节数。
///
/// `enabled == false` 表示不限速；`enabled == true` 且 `bytes == 0` 表示完全停止，
/// 必须按 0 上限处理而不是不限速。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpeedLimit {
    /// 限速值（字节/秒；禁用时也可能非零，例如 Transmission 预设）。
    pub bytes: u64,
    /// 是否启用（硬上限语义）。
    pub enabled: bool,
}

impl SpeedLimit {
    /// 硬上限语义：`None` 表示不限速，`Some(0)` 表示完全停止。
    #[must_use]
    pub const fn limit_cap(self) -> Option<u64> {
        if self.enabled { Some(self.bytes) } else { None }
    }
}
