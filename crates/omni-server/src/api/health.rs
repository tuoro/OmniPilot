use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::state::AppState;

/// `GET /health/live`：进程存活探针。
pub(crate) async fn live() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// `GET /health/ready`：数据库可用时返回 200，否则返回 503 同构错误。
pub(crate) async fn ready(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    state
        .db
        .health_check()
        .await
        .map_err(|_| ApiError::service_unavailable("not_ready", "服务尚未就绪"))?;
    Ok(Json(json!({"status": "ready"})))
}
