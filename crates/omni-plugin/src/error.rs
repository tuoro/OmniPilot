//! 插件/内置模块错误类型。

use thiserror::Error;

/// 内置模块与通知/Webhook 运行时错误。
#[derive(Debug, Error)]
pub enum PluginError {
    /// 存储层错误。
    #[error("storage error: {0}")]
    Storage(#[from] omni_storage::StorageError),
    /// 配置或输入不合法。
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// 同一模块的立即执行/定时任务已在运行（防重入）。
    #[error("module is already running: {0}")]
    Busy(String),
    /// 运行时内部错误。
    #[error("runtime error: {0}")]
    Internal(String),
}
