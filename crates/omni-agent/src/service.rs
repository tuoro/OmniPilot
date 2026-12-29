//! 纯原生 Rust MCP Server：Streamable HTTP JSON-RPC 2.0、Scoped API Key 与全链路审计。
//!
//! 不包含任何 LLM 客户端、System Prompt 或聊天记忆代理；仅提供受 Scope 与用户实时
//! 权限约束的工具调用面。API Key 只以 `SHA-256(raw_key)` 落库并在校验时执行常量时间
//! 摘要比对；认证同时核验 Key 启用状态、过期时间与所属用户实时 `is_active`。

use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use omni_storage::{McpApiKeyRepo, McpAuditRepo, NewMcpAuditLog, User, UserRepo};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq as _;

use crate::rate_limit::McpRateLimiter;
use crate::scope::{McpScope, TOOL_SPECS, find_tool, tool_input_schema};
use crate::tools::{
    McpContext, ToolError, execute_tool, sanitize_tool_text, tool_name_from_params,
};

/// MCP 请求体硬上限（256 KiB）。
pub const MCP_BODY_LIMIT_BYTES: usize = 256 * 1024;
/// API Key 固定前缀。
pub const MCP_KEY_PREFIX: &str = "omcp_";
/// 支持协商的 MCP 协议版本（优先最新）。
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// 默认协商协议版本。
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_AUDIT_METHOD_CHARS: usize = 64;
const MAX_ERROR_MESSAGE_CHARS: usize = 512;

/// 新生成 MCP API Key 的一次性材料。
#[derive(Debug, Clone)]
pub struct GeneratedMcpKey {
    /// 仅创建响应返回一次的明文 Key。
    pub raw_key: String,
    /// 固定前缀（展示用）。
    pub key_prefix: String,
    /// SHA-256 十六进制摘要（库内保存）。
    pub key_hash: String,
}

/// 计算 API Key 的 SHA-256 十六进制摘要。
#[must_use]
pub fn hash_api_key(raw_key: &str) -> String {
    let digest = Sha256::digest(raw_key.as_bytes());
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// 常量时间比较库内摘要与当前 Key 的摘要。
#[must_use]
pub fn verify_key_hash(stored_hash: &str, raw_key: &str) -> bool {
    let computed = hash_api_key(raw_key);
    if stored_hash.len() != computed.len() {
        return false;
    }
    bool::from(stored_hash.as_bytes().ct_eq(computed.as_bytes()))
}

/// 生成新的 `omcp_` API Key（32 字节 CSPRNG → base64url，无填充）。
pub fn generate_api_key() -> Result<GeneratedMcpKey, String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("random source unavailable: {error}"))?;
    let encoded = URL_SAFE_NO_PAD.encode(bytes);
    let raw_key = format!("{MCP_KEY_PREFIX}{encoded}");
    let key_prefix: String = raw_key.chars().take(12).collect();
    let key_hash = hash_api_key(&raw_key);
    Ok(GeneratedMcpKey {
        raw_key,
        key_prefix,
        key_hash,
    })
}

/// MCP HTTP 响应（由 omni-server 映射为 Axum 响应）。
#[derive(Debug, Clone)]
pub struct McpHttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 响应体（202 时为空）。
    pub body: Vec<u8>,
    /// 响应 Content-Type。
    pub content_type: &'static str,
}

impl McpHttpResponse {
    fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
            content_type: "application/json",
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            content_type: "application/json",
        }
    }
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect()
}

fn audit_method(raw: &str) -> String {
    let cleaned = truncate_chars(raw, MAX_AUDIT_METHOD_CHARS);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": truncate_chars(message, MAX_ERROR_MESSAGE_CHARS)}
    })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

struct AuthContext {
    key_id: i64,
    user: User,
    scopes: Vec<McpScope>,
}

struct ParsedRequest {
    id: Value,
    method: String,
    params: Value,
}

struct AuditFields {
    key_id: Option<i64>,
    user_id: Option<i64>,
    method: String,
    tool_name: Option<String>,
    status: &'static str,
    error_code: Option<String>,
    authenticated: bool,
}

/// 纯原生 MCP 服务。
#[derive(Clone)]
pub struct McpService {
    users: UserRepo,
    keys: McpApiKeyRepo,
    audit: McpAuditRepo,
    tools: McpContext,
    rate_limiter: Arc<McpRateLimiter>,
}

impl McpService {
    /// 构造 MCP 服务。
    #[must_use]
    pub fn new(
        users: UserRepo,
        keys: McpApiKeyRepo,
        audit: McpAuditRepo,
        tools: McpContext,
    ) -> Self {
        Self {
            users,
            keys,
            audit,
            tools,
            rate_limiter: Arc::new(McpRateLimiter::default()),
        }
    }

    /// 使用自定义限流器构造服务（仅测试用于快速触发限流）。
    #[doc(hidden)]
    #[must_use]
    pub fn with_rate_limiter(mut self, rate_limiter: Arc<McpRateLimiter>) -> Self {
        self.rate_limiter = rate_limiter;
        self
    }

    async fn write_audit(&self, fields: AuditFields, started: Instant) {
        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let entry = NewMcpAuditLog {
            key_id: fields.key_id,
            user_id: fields.user_id,
            method: audit_method(&fields.method),
            tool_name: fields.tool_name,
            status: fields.status.to_owned(),
            error_code: fields.error_code,
            duration_ms,
            authenticated: fields.authenticated,
        };
        if let Err(error) = self.audit.insert(&entry).await {
            tracing::warn!(error = %error, "failed to persist MCP audit log");
        }
    }

    /// 按任意客户端键（如 IP）检查限流；供 HTTP 边界在读取请求体前调用。
    pub fn check_rate_limit(&self, key: &str, now: u64) -> bool {
        self.rate_limiter.check(key, now)
    }

    /// 记录一次被限流的请求并返回 429 JSON-RPC 错误。
    pub async fn reject_rate_limited(
        &self,
        authorization: Option<&str>,
        now: u64,
    ) -> McpHttpResponse {
        let started = Instant::now();
        let auth = self.authenticate(authorization, now).await.ok();
        let (key_id, user_id, authenticated) = match &auth {
            Some(auth) => (Some(auth.key_id), Some(auth.user.id), true),
            None => (None, None, false),
        };
        self.write_audit(
            AuditFields {
                key_id,
                user_id,
                method: "unknown".to_owned(),
                tool_name: None,
                status: "denied",
                error_code: Some("rate_limited".to_owned()),
                authenticated,
            },
            started,
        )
        .await;
        McpHttpResponse::json(429, &rpc_error(Value::Null, -32029, "rate limit exceeded"))
    }

    /// 记录一次超大请求体（413）并返回 JSON-RPC 错误。
    pub async fn reject_payload_too_large(
        &self,
        authorization: Option<&str>,
        now: u64,
    ) -> McpHttpResponse {
        let started = Instant::now();
        let auth = self.authenticate(authorization, now).await.ok();
        let (key_id, user_id, authenticated) = match &auth {
            Some(auth) => (Some(auth.key_id), Some(auth.user.id), true),
            None => (None, None, false),
        };
        self.write_audit(
            AuditFields {
                key_id,
                user_id,
                method: "unknown".to_owned(),
                tool_name: None,
                status: "denied",
                error_code: Some("payload_too_large".to_owned()),
                authenticated,
            },
            started,
        )
        .await;
        McpHttpResponse::json(
            413,
            &rpc_error(Value::Null, -32600, "request body too large"),
        )
    }

    async fn authenticate(
        &self,
        authorization: Option<&str>,
        now: u64,
    ) -> Result<AuthContext, (&'static str, &'static str)> {
        let Some(header) = authorization else {
            return Err(("unauthorized", "missing Authorization header"));
        };
        let header = header.trim();
        let Some((scheme, token)) = header.split_once(' ') else {
            return Err(("unauthorized", "Authorization must use Bearer scheme"));
        };
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(("unauthorized", "Authorization must use Bearer scheme"));
        }
        let token = token.trim();
        if !token.starts_with(MCP_KEY_PREFIX)
            || token.len() > 128
            || token
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(("unauthorized", "invalid MCP API key"));
        }
        let key = self
            .keys
            .find_by_hash(&hash_api_key(token))
            .await
            .map_err(|_| ("storage_error", "key lookup failed"))?
            .ok_or(("unauthorized", "invalid MCP API key"))?;
        if !verify_key_hash(&key.key_hash, token) {
            return Err(("unauthorized", "invalid MCP API key"));
        }
        if !key.is_active {
            return Err(("unauthorized", "MCP API key is inactive"));
        }
        let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
        if key
            .expires_at
            .is_some_and(|expires_at| expires_at <= now_i64)
        {
            return Err(("unauthorized", "MCP API key has expired"));
        }
        let user = self
            .users
            .get_by_id(key.user_id)
            .await
            .map_err(|_| ("storage_error", "user lookup failed"))?
            .ok_or(("unauthorized", "key owner no longer exists"))?;
        if !user.is_active {
            return Err(("unauthorized", "key owner is inactive"));
        }
        let scopes = key
            .scopes
            .iter()
            .filter_map(|scope| scope.parse::<McpScope>().ok())
            .collect();
        let _ = self.keys.touch_last_used(key.id, now_i64).await;
        Ok(AuthContext {
            key_id: key.id,
            user,
            scopes,
        })
    }

    fn parse_request(value: &Value) -> Result<ParsedRequest, &'static str> {
        let Some(object) = value.as_object() else {
            return Err("request must be a JSON object");
        };
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err("jsonrpc must be 2.0");
        }
        let Some(method) = object
            .get("method")
            .and_then(Value::as_str)
            .filter(|method| !method.trim().is_empty())
        else {
            return Err("method is required");
        };
        Ok(ParsedRequest {
            id: object.get("id").cloned().unwrap_or(Value::Null),
            method: audit_method(method),
            params: object.get("params").cloned().unwrap_or(Value::Null),
        })
    }

    fn list_tools(&self, auth: &AuthContext) -> Vec<Value> {
        TOOL_SPECS
            .iter()
            .filter(|spec| {
                auth.scopes.contains(&spec.scope)
                    && (!spec.superuser_only || auth.user.is_superuser)
            })
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "inputSchema": tool_input_schema(spec.name),
                })
            })
            .collect()
    }

    /// 处理一次 MCP HTTP 调用；所有路径（含鉴权失败/越权/失败）都会写审计日志。
    pub async fn handle_http(
        &self,
        authorization: Option<&str>,
        query: Option<&str>,
        body: &[u8],
        now: u64,
    ) -> McpHttpResponse {
        let started = Instant::now();
        let parsed_body = serde_json::from_slice::<Value>(body).ok();
        let parsed_method = parsed_body
            .as_ref()
            .and_then(|value| value.get("method"))
            .and_then(Value::as_str)
            .map(audit_method);
        let parsed_tool = parsed_body
            .as_ref()
            .and_then(|value| value.get("params"))
            .and_then(tool_name_from_params);
        let parsed_id = parsed_body
            .as_ref()
            .and_then(|value| value.get("id"))
            .cloned()
            .unwrap_or(Value::Null);

        if query.is_some() {
            self.write_audit(
                AuditFields {
                    key_id: None,
                    user_id: None,
                    authenticated: false,
                    method: parsed_method
                        .clone()
                        .unwrap_or_else(|| "unknown".to_owned()),
                    tool_name: parsed_tool,
                    status: "denied",
                    error_code: Some("query_not_allowed".to_owned()),
                },
                started,
            )
            .await;
            return McpHttpResponse::json(
                401,
                &rpc_error(
                    parsed_id,
                    -32001,
                    "query string authentication is not allowed",
                ),
            );
        }

        let auth = match self.authenticate(authorization, now).await {
            Ok(auth) => auth,
            Err((code, message)) => {
                self.write_audit(
                    AuditFields {
                        key_id: None,
                        user_id: None,
                        authenticated: false,
                        method: parsed_method
                            .clone()
                            .unwrap_or_else(|| "unknown".to_owned()),
                        tool_name: parsed_tool,
                        status: "denied",
                        error_code: Some(code.to_owned()),
                    },
                    started,
                )
                .await;
                return McpHttpResponse::json(401, &rpc_error(parsed_id, -32001, message));
            }
        };

        if !self
            .rate_limiter
            .check(&format!("key:{}", auth.key_id), now)
        {
            self.write_audit(
                AuditFields {
                    key_id: Some(auth.key_id),
                    user_id: Some(auth.user.id),
                    authenticated: true,
                    method: parsed_method
                        .clone()
                        .unwrap_or_else(|| "unknown".to_owned()),
                    tool_name: parsed_tool.clone(),
                    status: "denied",
                    error_code: Some("rate_limited".to_owned()),
                },
                started,
            )
            .await;
            return McpHttpResponse::json(
                429,
                &rpc_error(parsed_id, -32029, "rate limit exceeded"),
            );
        }

        let Some(body_value) = parsed_body else {
            self.write_audit(
                AuditFields {
                    key_id: Some(auth.key_id),
                    authenticated: true,
                    user_id: Some(auth.user.id),
                    method: "invalid_json".to_owned(),
                    tool_name: None,
                    status: "error",
                    error_code: Some("parse_error".to_owned()),
                },
                started,
            )
            .await;
            return McpHttpResponse::json(200, &rpc_error(Value::Null, -32700, "parse error"));
        };

        let request = match Self::parse_request(&body_value) {
            Ok(request) => request,
            Err(message) => {
                self.write_audit(
                    AuditFields {
                        key_id: Some(auth.key_id),
                        authenticated: true,
                        user_id: Some(auth.user.id),
                        method: "invalid_request".to_owned(),
                        tool_name: None,
                        status: "error",
                        error_code: Some("invalid_request".to_owned()),
                    },
                    started,
                )
                .await;
                return McpHttpResponse::json(200, &rpc_error(parsed_id, -32600, message));
            }
        };
        let tool_name = if request.method == "tools/call" {
            tool_name_from_params(&request.params)
        } else {
            None
        };

        match request.method.as_str() {
            "initialize" => {
                let requested = request
                    .params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PROTOCOL_VERSION);
                let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    DEFAULT_PROTOCOL_VERSION
                };
                let result = json!({
                    "protocolVersion": negotiated,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {
                        "name": "OmniPilot",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                self.write_audit(
                    AuditFields {
                        key_id: Some(auth.key_id),
                        authenticated: true,
                        user_id: Some(auth.user.id),
                        method: request.method,
                        tool_name: None,
                        status: "ok",
                        error_code: None,
                    },
                    started,
                )
                .await;
                McpHttpResponse::json(200, &rpc_result(request.id, result))
            }
            "notifications/initialized" => {
                self.write_audit(
                    AuditFields {
                        key_id: Some(auth.key_id),
                        authenticated: true,
                        user_id: Some(auth.user.id),
                        method: request.method,
                        tool_name: None,
                        status: "ok",
                        error_code: None,
                    },
                    started,
                )
                .await;
                McpHttpResponse::empty(202)
            }
            "ping" => {
                self.write_audit(
                    AuditFields {
                        key_id: Some(auth.key_id),
                        authenticated: true,
                        user_id: Some(auth.user.id),
                        method: request.method,
                        tool_name: None,
                        status: "ok",
                        error_code: None,
                    },
                    started,
                )
                .await;
                McpHttpResponse::json(200, &rpc_result(request.id, json!({})))
            }
            "tools/list" => {
                let tools = self.list_tools(&auth);
                self.write_audit(
                    AuditFields {
                        key_id: Some(auth.key_id),
                        authenticated: true,
                        user_id: Some(auth.user.id),
                        method: request.method,
                        tool_name: None,
                        status: "ok",
                        error_code: None,
                    },
                    started,
                )
                .await;
                McpHttpResponse::json(200, &rpc_result(request.id, json!({"tools": tools})))
            }
            "tools/call" => {
                let Some(name) = request.params.get("name").and_then(Value::as_str) else {
                    self.write_audit(
                        AuditFields {
                            key_id: Some(auth.key_id),
                            authenticated: true,
                            user_id: Some(auth.user.id),
                            method: request.method,
                            tool_name,
                            status: "error",
                            error_code: Some("invalid_params".to_owned()),
                        },
                        started,
                    )
                    .await;
                    return McpHttpResponse::json(
                        200,
                        &rpc_error(request.id, -32602, "tool name is required"),
                    );
                };
                let name = truncate_chars(name, 64);
                let Some(spec) = find_tool(&name) else {
                    self.write_audit(
                        AuditFields {
                            key_id: Some(auth.key_id),
                            authenticated: true,
                            user_id: Some(auth.user.id),
                            method: request.method,
                            tool_name: Some(name),
                            status: "error",
                            error_code: Some("tool_not_found".to_owned()),
                        },
                        started,
                    )
                    .await;
                    return McpHttpResponse::json(
                        200,
                        &rpc_error(request.id, -32601, "tool not found"),
                    );
                };
                let allowed = auth.scopes.contains(&spec.scope)
                    && (!spec.superuser_only || auth.user.is_superuser);
                if !allowed {
                    self.write_audit(
                        AuditFields {
                            key_id: Some(auth.key_id),
                            authenticated: true,
                            user_id: Some(auth.user.id),
                            method: request.method,
                            tool_name: Some(name),
                            status: "denied",
                            error_code: Some("forbidden".to_owned()),
                        },
                        started,
                    )
                    .await;
                    return McpHttpResponse::json(
                        200,
                        &rpc_error(
                            request.id,
                            -32003,
                            "forbidden: insufficient scope or privilege",
                        ),
                    );
                }
                let arguments = match request.params.get("arguments") {
                    None | Some(Value::Null) => json!({}),
                    Some(value) => value.clone(),
                };
                if !arguments.is_object() {
                    self.write_audit(
                        AuditFields {
                            key_id: Some(auth.key_id),
                            authenticated: true,
                            user_id: Some(auth.user.id),
                            method: request.method,
                            tool_name: Some(name),
                            status: "error",
                            error_code: Some("invalid_params".to_owned()),
                        },
                        started,
                    )
                    .await;
                    return McpHttpResponse::json(
                        200,
                        &rpc_error(request.id, -32602, "arguments must be an object"),
                    );
                }
                match execute_tool(&self.tools, &auth.user, &name, &arguments).await {
                    Ok(result) => {
                        // 工具层 serialize_sanitized 已完成脱敏，这里不再对同一结果
                        // 重复做全量脱敏。
                        let text =
                            serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_owned());
                        self.write_audit(
                            AuditFields {
                                key_id: Some(auth.key_id),
                                authenticated: true,
                                user_id: Some(auth.user.id),
                                method: request.method,
                                tool_name: Some(name),
                                status: "ok",
                                error_code: None,
                            },
                            started,
                        )
                        .await;
                        McpHttpResponse::json(
                            200,
                            &rpc_result(
                                request.id,
                                json!({
                                    "content": [{"type": "text", "text": text}],
                                    "isError": false
                                }),
                            ),
                        )
                    }
                    Err(ToolError::InvalidParams(message)) => {
                        self.write_audit(
                            AuditFields {
                                key_id: Some(auth.key_id),
                                authenticated: true,
                                user_id: Some(auth.user.id),
                                method: request.method,
                                tool_name: Some(name),
                                status: "error",
                                error_code: Some("invalid_params".to_owned()),
                            },
                            started,
                        )
                        .await;
                        let message =
                            truncate_chars(&sanitize_tool_text(&message), MAX_ERROR_MESSAGE_CHARS);
                        McpHttpResponse::json(200, &rpc_error(request.id, -32602, &message))
                    }
                    Err(ToolError::Execution(message)) => {
                        self.write_audit(
                            AuditFields {
                                key_id: Some(auth.key_id),
                                authenticated: true,
                                user_id: Some(auth.user.id),
                                method: request.method,
                                tool_name: Some(name),
                                status: "error",
                                error_code: Some("execution_error".to_owned()),
                            },
                            started,
                        )
                        .await;
                        McpHttpResponse::json(
                            200,
                            &rpc_result(
                                request.id,
                                json!({
                                    "content": [{"type": "text", "text": truncate_chars(&sanitize_tool_text(&message), MAX_ERROR_MESSAGE_CHARS)}],
                                    "isError": true
                                }),
                            ),
                        )
                    }
                }
            }
            _ => {
                if request.id.is_null() {
                    self.write_audit(
                        AuditFields {
                            key_id: Some(auth.key_id),
                            authenticated: true,
                            user_id: Some(auth.user.id),
                            method: request.method,
                            tool_name,
                            status: "error",
                            error_code: Some("method_not_found".to_owned()),
                        },
                        started,
                    )
                    .await;
                    McpHttpResponse::empty(202)
                } else {
                    self.write_audit(
                        AuditFields {
                            key_id: Some(auth.key_id),
                            authenticated: true,
                            user_id: Some(auth.user.id),
                            method: request.method,
                            tool_name,
                            status: "error",
                            error_code: Some("method_not_found".to_owned()),
                        },
                        started,
                    )
                    .await;
                    McpHttpResponse::json(200, &rpc_error(request.id, -32601, "method not found"))
                }
            }
        }
    }
}
