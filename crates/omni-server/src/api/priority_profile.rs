//! 资源优先级方案 API（`/api/v1/priority-profiles/*`）。
//!
//! 登录用户可读（列表/详情），仅超级管理员可创建/修改/删除。方案规则以
//! 强类型 [`PriorityProfileRules`] 接收与校验，落库为规范化 JSON（≤ 16 KiB）。

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use omni_core::Page;
use omni_engine::{PriorityProfileRules, parse_priority_profile_rules};
use omni_storage::{
    MAX_PRIORITY_DESCRIPTION_CHARS, MAX_PRIORITY_NAME_CHARS, MAX_PRIORITY_RULES_BYTES,
    NewPriorityProfile, PriorityProfilePatch, PriorityProfileRecord, StorageError,
};
use serde::{Deserialize, Serialize};

use crate::api::validation::{
    EmptyQuery, PageQuery, body_rejection, field_error, parse_pagination, path_rejection,
    query_rejection,
};
use crate::auth::{AuthUser, Superuser};
use crate::error::ApiError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PriorityProfileCreateRequest {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    rules: Option<PriorityProfileRules>,
    #[serde(default)]
    rules_json: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PriorityProfilePatchRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_default: Option<bool>,
    #[serde(default)]
    rules: Option<PriorityProfileRules>,
    #[serde(default)]
    rules_json: Option<String>,
}

/// API 响应视图：同时暴露强类型 `rules` 与持久化 `rules_json`。
#[derive(Debug, Serialize)]
pub(crate) struct PriorityProfileView {
    id: i64,
    name: String,
    description: String,
    is_default: bool,
    rules: PriorityProfileRules,
    rules_json: String,
    created_at: i64,
    updated_at: i64,
}

fn validate_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_PRIORITY_NAME_CHARS {
        return Err(field_error(
            "body",
            "name",
            format!("name 长度须为 1 至 {MAX_PRIORITY_NAME_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error("body", "name", "name 不能包含控制字符"));
    }
    Ok(trimmed.to_owned())
}

fn validate_description(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_PRIORITY_DESCRIPTION_CHARS {
        return Err(field_error(
            "body",
            "description",
            format!("description 不能超过 {MAX_PRIORITY_DESCRIPTION_CHARS} 个字符"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(field_error(
            "body",
            "description",
            "description 不能包含控制字符",
        ));
    }
    Ok(trimmed.to_owned())
}

fn rules_from_parts(
    rules: Option<PriorityProfileRules>,
    rules_json: Option<String>,
) -> Result<PriorityProfileRules, ApiError> {
    match (rules, rules_json) {
        (Some(_), Some(_)) => Err(field_error(
            "body",
            "rules",
            "rules 与 rules_json 只能提供一个",
        )),
        (Some(rules), None) => rules
            .normalized()
            .map_err(|error| field_error("body", &format!("rules.{}", error.field), error.message)),
        (None, Some(raw)) => {
            if raw.len() > MAX_PRIORITY_RULES_BYTES {
                return Err(field_error(
                    "body",
                    "rules",
                    format!("rules 不能超过 {MAX_PRIORITY_RULES_BYTES} 字节"),
                ));
            }
            parse_priority_profile_rules(&raw).map_err(|error| {
                field_error(
                    "body",
                    "rules_json",
                    format!("{}: {}", error.field, error.message),
                )
            })
        }
        (None, None) => PriorityProfileRules::default()
            .normalized()
            .map_err(|error| field_error("body", &format!("rules.{}", error.field), error.message)),
    }
}

fn encode_rules(rules: &PriorityProfileRules) -> Result<String, ApiError> {
    let encoded = serde_json::to_string(rules).map_err(ApiError::internal)?;
    if encoded.len() > MAX_PRIORITY_RULES_BYTES {
        return Err(field_error(
            "body",
            "rules",
            format!("rules 归一化后不能超过 {MAX_PRIORITY_RULES_BYTES} 字节"),
        ));
    }
    Ok(encoded)
}

fn map_storage(error: StorageError) -> ApiError {
    match error {
        StorageError::Conflict(message) if message.contains("limit") => {
            field_error("body", "profiles", message)
        }
        StorageError::Conflict(message) => ApiError::conflict("conflict", message),
        StorageError::InvalidData(message) => field_error("body", "request", message),
        other => ApiError::internal(other),
    }
}

fn view(record: PriorityProfileRecord) -> Result<PriorityProfileView, ApiError> {
    let rules = parse_priority_profile_rules(&record.rules_json).map_err(|error| {
        ApiError::internal(format!("stored priority profile rules invalid: {error}"))
    })?;
    Ok(PriorityProfileView {
        id: record.id,
        name: record.name,
        description: record.description,
        is_default: record.is_default,
        rules,
        rules_json: record.rules_json,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

/// `GET /api/v1/priority-profiles`（登录用户，1-based 分页）。
pub(crate) async fn list_priority_profiles(
    State(state): State<AppState>,
    _auth: AuthUser,
    query: Result<Query<PageQuery>, QueryRejection>,
) -> Result<Json<Page<PriorityProfileView>>, ApiError> {
    let Query(query) = query.map_err(|_| query_rejection())?;
    let (page, page_size) = parse_pagination(query.page, query.page_size)?;
    let (items, total) = state
        .priority_profiles
        .list_page(page, page_size)
        .await
        .map_err(map_storage)?;
    let views = items.into_iter().map(view).collect::<Result<Vec<_>, _>>()?;
    Ok(Json(Page::new(views, total, page, page_size)))
}

/// `POST /api/v1/priority-profiles`（超管，`201 Created`）。
pub(crate) async fn create_priority_profile(
    State(state): State<AppState>,
    _admin: Superuser,
    payload: Result<Json<PriorityProfileCreateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = validate_name(&request.name)?;
    let description = match request.description.as_deref() {
        Some(raw) => validate_description(raw)?,
        None => String::new(),
    };
    let rules = rules_from_parts(request.rules, request.rules_json)?;
    let rules_json = encode_rules(&rules)?;
    let created = state
        .priority_profiles
        .create(&NewPriorityProfile {
            name,
            description,
            is_default: request.is_default.unwrap_or(false),
            rules_json,
        })
        .await
        .map_err(map_storage)?;
    Ok((StatusCode::CREATED, Json(view(created)?)).into_response())
}

/// `GET /api/v1/priority-profiles/{id}`（登录用户）。
pub(crate) async fn get_priority_profile(
    State(state): State<AppState>,
    _auth: AuthUser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Json<PriorityProfileView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let record = state
        .priority_profiles
        .get_by_id(id)
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("优先级方案不存在"))?;
    Ok(Json(view(record)?))
}

/// `PATCH /api/v1/priority-profiles/{id}`（超管）。
pub(crate) async fn patch_priority_profile(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    payload: Result<Json<PriorityProfilePatchRequest>, JsonRejection>,
) -> Result<Json<PriorityProfileView>, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let Json(request) = payload.map_err(|_| body_rejection())?;
    let name = request.name.as_deref().map(validate_name).transpose()?;
    let description = request
        .description
        .as_deref()
        .map(validate_description)
        .transpose()?;
    let rules_json = if request.rules.is_some() || request.rules_json.is_some() {
        let rules = rules_from_parts(request.rules, request.rules_json)?;
        Some(encode_rules(&rules)?)
    } else {
        None
    };
    let updated = state
        .priority_profiles
        .update(
            id,
            &PriorityProfilePatch {
                name,
                description,
                is_default: request.is_default,
                rules_json,
            },
        )
        .await
        .map_err(map_storage)?
        .ok_or_else(|| ApiError::not_found("优先级方案不存在"))?;
    Ok(Json(view(updated)?))
}

/// `DELETE /api/v1/priority-profiles/{id}`（超管，`204 No Content`）。
pub(crate) async fn delete_priority_profile(
    State(state): State<AppState>,
    _admin: Superuser,
    path: Result<Path<i64>, PathRejection>,
    _query: EmptyQuery,
) -> Result<Response, ApiError> {
    let Path(id) = path.map_err(|_| path_rejection())?;
    let deleted = state
        .priority_profiles
        .delete(id)
        .await
        .map_err(map_storage)?;
    if deleted {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::not_found("优先级方案不存在"))
    }
}
