//! 音乐库错误类型。

use thiserror::Error;

/// 音乐标签/扫描/整理/刮削统一错误。
#[derive(Debug, Error, Clone)]
pub enum MusicError {
    /// 文件 I/O 并发槽已满（API 映射为 429）。
    #[error("music file io is busy; retry later")]
    Busy,
    /// 刮削请求限流队列已满或等待超时（API 映射为 429）。
    #[error("music scrape rate limited: {0}")]
    RateLimited(String),
    /// 路径不合法或越界。
    #[error("invalid path: {0}")]
    InvalidPath(String),
    /// 音频扩展名不在白名单内。
    #[error("unsupported audio extension")]
    InvalidExtension,
    /// 文件系统错误。
    #[error("file io failed: {0}")]
    Io(String),
    /// 音频标签读写失败。
    #[error("audio tag error: {0}")]
    Tag(String),
    /// 外部刮削服务错误（已脱敏）。
    #[error("music scrape error: {0}")]
    Scrape(String),
    /// 资源不存在。
    #[error("not found: {0}")]
    NotFound(String),
    /// 目标已存在或操作冲突。
    #[error("conflict: {0}")]
    Conflict(String),
    /// 输入参数不合法。
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

impl From<std::io::Error> for MusicError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<omni_clients::ClientError> for MusicError {
    fn from(error: omni_clients::ClientError) -> Self {
        Self::Scrape(error.to_string())
    }
}
