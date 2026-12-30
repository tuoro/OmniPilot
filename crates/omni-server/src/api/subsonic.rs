//! Subsonic 隔离凭据管理 API（`/api/v1/subsonic/credentials`）。
//!
//! 每个已登录用户只能管理自己的 Subsonic 隔离凭据：API Key 与 `app_password`
//! 仅在生成/轮换的响应中一次性返回，绝不落明文、绝不写日志；GET 只返回是否已配置
//! 与时间戳。用户主登录密码与 Subsonic 隔离密码完全独立。

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, HeaderValue};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use omni_storage::StorageError;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;

/// `GET /api/v1/subsonic/credentials` 响应：绝不包含密钥或密码。
#[derive(Debug, Serialize)]
struct SubsonicCredentialStatus {
    configured: bool,
    created_at: Option<i64>,
    updated_at: Option<i64>,
}

/// `POST /api/v1/subsonic/credentials` 响应：一次性返回明文凭据。
#[derive(Serialize)]
struct SubsonicCredentialIssued {
    api_key: String,
    app_password: String,
    created_at: i64,
    updated_at: i64,
}

fn no_store() -> HeaderValue {
    HeaderValue::from_static("no-store")
}

fn map_storage_error(error: StorageError) -> ApiError {
    match error {
        StorageError::Conflict(message) => {
            ApiError::conflict("subsonic_credentials_conflict", message)
        }
        StorageError::NotFound(message) => ApiError::not_found(message),
        other => ApiError::internal(other),
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N], ApiError> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    Ok(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// `GET /api/v1/subsonic/credentials`：查询当前用户是否已配置 Subsonic 隔离凭据。
pub(crate) async fn get_credentials(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Response, ApiError> {
    let record = state
        .subsonic_credentials
        .get(auth.user.id)
        .await
        .map_err(map_storage_error)?;
    let body = match record {
        Some(record) => SubsonicCredentialStatus {
            configured: true,
            created_at: Some(record.created_at),
            updated_at: Some(record.updated_at),
        },
        None => SubsonicCredentialStatus {
            configured: false,
            created_at: None,
            updated_at: None,
        },
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(CACHE_CONTROL, no_store());
    Ok(response)
}

/// `POST /api/v1/subsonic/credentials`：生成/轮换隔离凭据并一次性返回明文。
pub(crate) async fn create_credentials(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Response, ApiError> {
    let api_key = format!("opsub_{}", URL_SAFE_NO_PAD.encode(random_bytes::<32>()?));
    let app_password = URL_SAFE_NO_PAD.encode(random_bytes::<18>()?);
    let api_key_hash = sha256_hex(api_key.as_bytes());
    let record = state
        .subsonic_credentials
        .upsert(auth.user.id, &api_key_hash, &app_password)
        .await
        .map_err(map_storage_error)?;
    let body = SubsonicCredentialIssued {
        api_key,
        app_password,
        created_at: record.created_at,
        updated_at: record.updated_at,
    };
    let mut response = Json(body).into_response();
    response.headers_mut().insert(CACHE_CONTROL, no_store());
    Ok(response)
}

/// `DELETE /api/v1/subsonic/credentials`：立即撤销当前用户的全部 Subsonic 隔离凭据。
pub(crate) async fn delete_credentials(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Response, ApiError> {
    state
        .subsonic_credentials
        .delete(auth.user.id)
        .await
        .map_err(map_storage_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
