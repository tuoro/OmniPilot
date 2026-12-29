//! OmniPilot 纯原生 Rust MCP Server（无任何 LLM 客户端、System Prompt 或聊天记忆）。
//!
//! 提供强类型 [`McpScope`] 权限模型、Scoped API Key 常量时间摘要校验、工具最小暴露
//! 与全链路审计；工具执行严格绑定 Key 所属用户的实时 `user_id`/`is_superuser`，
//! 输出统一脱敏，绝不泄露凭据或宿主机敏感路径。

mod rate_limit;
mod scope;
mod service;
mod tools;

pub use rate_limit::{
    MCP_RATE_LIMIT_CAPACITY, MCP_RATE_LIMIT_MAX_ENTRIES_PER_SHARD, MCP_RATE_LIMIT_REFILL_PER_SEC,
    MCP_RATE_LIMIT_SHARDS, McpRateLimiter,
};
pub use scope::{McpScope, TOOL_SPECS, ToolSpec, find_tool, tool_input_schema};
pub use service::{
    DEFAULT_PROTOCOL_VERSION, GeneratedMcpKey, MCP_BODY_LIMIT_BYTES, MCP_KEY_PREFIX,
    McpHttpResponse, McpService, SUPPORTED_PROTOCOL_VERSIONS, generate_api_key, hash_api_key,
    verify_key_hash,
};
pub use tools::{McpContext, sanitize_tool_output};
