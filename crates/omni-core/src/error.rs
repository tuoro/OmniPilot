use thiserror::Error;

/// OmniPilot 统一错误类型。
#[derive(Debug, Error)]
pub enum Error {
    /// 配置无效或缺失。
    #[error("invalid configuration: {0}")]
    Config(String),
    /// 文件系统或其它 I/O 失败。
    #[error("i/o failed: {0}")]
    Io(#[from] std::io::Error),
}

/// OmniPilot 统一结果类型。
pub type Result<T> = std::result::Result<T, Error>;
