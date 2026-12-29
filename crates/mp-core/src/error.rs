use thiserror::Error;

/// OmniPilot 统一错误类型。
#[derive(Debug, Error)]
pub enum Error {
    /// 配置无效或缺失。
    #[error("invalid configuration: {0}")]
    Config(String),
    /// 输入参数不合法。
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// 请求的资源不存在。
    #[error("resource not found: {0}")]
    NotFound(String),
    /// JSON 序列化或反序列化失败。
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    /// 文件系统或其它 I/O 失败。
    #[error("i/o failed: {0}")]
    Io(#[from] std::io::Error),
}

/// OmniPilot 统一结果类型。
pub type Result<T> = std::result::Result<T, Error>;
