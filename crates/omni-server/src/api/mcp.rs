//! MCP 端点与 API Key/审计管理 API（`/api/v1/mcp/*`）。

use std::net::SocketAddr;
use std::str::FromStr;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{ConnectInfo, Path, Query, Request as AxumRequest, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use omni_agent::{McpHttpResponse, McpScope, generate_api_key};
use omni_core::Page;
use omni_storage::{McpApiKeyRecord, NewMcpApiKey};
use serde::{Deserialize, Serialize};

use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, field_error, parse_pagination, path_rejection,
    query_rejection,
};
use crate::auth::{AuthUser, SingleHeader, single_header};
use crate::error::ApiError;
use crate::state::AppState;

const MAX_KEY_NAME_CHARS: usize = 64;
const MAX_EXPIRY_DAYS: i64 = 3_650;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateMcpKeyRequest {
    name: String,
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    expires_at: Option<i64>,
    #[serde(default)]
    expires_in_days: Option<i64>,
}

#[derive(Debug, Serialize)]
struct CreatedMcpKeyResponse {
    #[serde(flatten)]
    key: McpApiKeyRecord,
    raw_key: String,
}

/// `POST /api/v1/mcp`：Streamable HTTP JSON-RPC 2.0（请求体硬上限 256 KiB）。
pub(crate) async fn mcp_endpoint(
    State(state): State<AppState>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    request: AxumRequest,
) -> Response {
    let (parts, body) = request.into_parts();
    let authorization = match single_header(&parts.headers, AUTHORIZATION.as_str()) {
        SingleHeader::Single(value) => Some(value.to_owned()),
        SingleHeader::Absent | SingleHeader::Invalid => None,
    };
    let query = parts.uri.query().map(str::to_owned);
    let now = u64::try_from(omni_storage::unix_now()).unwrap_or(0);
    let xff_values: Vec<&[u8]> = parts
        .headers
        .get_all("x-forwarded-for")
        .iter()
        .map(axum::http::HeaderValue::as_bytes)
        .collect();
    let client_ip = state
        .security
        .trusted_proxies
        .resolve_client_ip_bytes(address.ip(), &xff_values)
        .to_string();
    if !state.mcp.check_rate_limit(&format!("ip:{client_ip}"), now) {
        let response = state
            .mcp
            .reject_rate_limited(authorization.as_deref(), now)
            .await;
        return mcp_response_to_http(response);
    }
    let bytes = match to_bytes(body, omni_agent::MCP_BODY_LIMIT_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let response = state
                .mcp
                .reject_payload_too_large(authorization.as_deref(), now)
                .await;
            return mcp_response_to_http(response);
        }
    };
    let response = state
        .mcp
        .handle_http(authorization.as_deref(), query.as_deref(), &bytes, now)
        .await;
    mcp_response_to_http(response)
}

fn mcp_response_to_http(response: McpHttpResponse) -> Response {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut http = Response::new(Body::from(response.body));
    *http.status_mut() = status;
    if let Ok(value) = axum::http::HeaderValue::from_str(response.content_type) {
        http.headers_mut().insert(CONTENT_TYPE, value);
    }
    http
}

/// `GET /api/v1/mcp/keys`。
pub(crate) async fn list_mcp_keys(
    State(state): State<AppState>,
    auth: AuthUser,
    _query: EmptyQuery,
) -> Result<Json<Vec<McpApiKeyRecord>>, ApiError> {
    let keys = if auth.user.is_superuser {
        state.mcp_keys.list_all().await
    } else {
        state.mcp_keys.list_for_user(auth.user.id).await
    }
    .map_err(map_storage_error)?;
    Ok(Json(keys))
}

/// `POST /api/v1/mcp/keys`（201 Created；仅此处返回一次 `raw_key`）。
pub(crate) async fn create_mcp_key(
    State(state): State<AppState>,
    auth: AuthUser,
    _query: EmptyQuery,
    payload: Result<Json<CreateMcpKeyRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > MAX_KEY_NAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("name 须为 1..={MAX_KEY_NAME_CHARS} 个字符"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(field_error("body", "name", "name 不能包含控制字符"));
    }
    let scopes: Vec<McpScope> = match request.scopes {
        Some(raw_scopes) => {
            if raw_scopes.is_empty() {
                return Err(field_error("body", "scopes", "scopes 不能为空"));
            }
            let mut parsed = Vec::with_capacity(raw_scopes.len());
            for raw in raw_scopes {
                let scope = McpScope::from_str(raw.trim())
                    .map_err(|_| field_error("body", "scopes", "存在未知的 scope"))?;
                if !parsed.contains(&scope) {
                    parsed.push(scope);
                }
            }
            parsed
        }
        None => McpScope::DEFAULT_READ_ONLY.to_vec(),
    };
    let now = omni_storage::unix_now();
    let expires_at = match (request.expires_at, request.expires_in_days) {
        (Some(_), Some(_)) => {
            return Err(field_error(
                "body",
                "expires_at",
                "expires_at 与 expires_in_days 只能提供一个",
            ));
        }
        (Some(expires_at), None) => {
            if expires_at <= now {
                return Err(field_error(
                    "body",
                    "expires_at",
                    "expires_at 必须晚于当前时间",
                ));
            }
            let max_expires_at = now.saturating_add(MAX_EXPIRY_DAYS.saturating_mul(86_400));
            if expires_at > max_expires_at {
                return Err(field_error(
                    "body",
                    "expires_at",
                    format!("expires_at 不能超过当前时间后 {MAX_EXPIRY_DAYS} 天"),
                ));
            }
            Some(expires_at)
        }
        (None, Some(days)) => {
            if !(1..=MAX_EXPIRY_DAYS).contains(&days) {
                return Err(field_error(
                    "body",
                    "expires_in_days",
                    format!("expires_in_days 须在 1..={MAX_EXPIRY_DAYS} 之间"),
                ));
            }
            Some(now.saturating_add(days.saturating_mul(86_400)))
        }
        (None, None) => None,
    };
    let generated = generate_api_key().map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "key_generation_failed",
            error,
        )
    })?;
    let scopes: Vec<String> = scopes
        .iter()
        .map(|scope| scope.as_str().to_owned())
        .collect();
    let key = state
        .mcp_keys
        .create(&NewMcpApiKey {
            user_id: auth.user.id,
            name: name.to_owned(),
            key_prefix: generated.key_prefix,
            key_hash: generated.key_hash,
            scopes,
            expires_at,
        })
        .await
        .map_err(map_storage_error)?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedMcpKeyResponse {
            key,
            raw_key: generated.raw_key,
        }),
    )
        .into_response())
}

/// `DELETE /api/v1/mcp/keys/{id}`（204 No Content）。
pub(crate) async fn delete_mcp_key(
    State(state): State<AppState>,
    auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<StatusCode, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let owner = if auth.user.is_superuser {
        None
    } else {
        Some(auth.user.id)
    };
    let deleted = state
        .mcp_keys
        .delete_owned(id, owner)
        .await
        .map_err(map_storage_error)?;
    if !deleted {
        return Err(ApiError::not_found("MCP API Key 不存在"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/mcp/audit`（1-based 分页；普通用户仅自己，超管全量）。
pub(crate) async fn list_mcp_audit(
    State(state): State<AppState>,
    auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<omni_storage::McpAuditRecord>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let filter = if auth.user.is_superuser {
        None
    } else {
        Some(auth.user.id)
    };
    let (items, total) = state
        .mcp_audit
        .list_page(filter, page, page_size)
        .await
        .map_err(map_storage_error)?;
    Ok(Json(Page::new(items, total, page, page_size)))
}

fn map_storage_error(error: omni_storage::StorageError) -> ApiError {
    match error {
        omni_storage::StorageError::Conflict(message) => {
            ApiError::conflict("mcp_key_conflict", message)
        }
        omni_storage::StorageError::InvalidData(message) => field_error("body", "input", message),
        other => {
            tracing::warn!("mcp storage operation failed: {other}");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                "内部存储错误",
            )
        }
    }
}
