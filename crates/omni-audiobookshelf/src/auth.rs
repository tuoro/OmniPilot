//! Audiobookshelf fail-closed Bearer 认证提取器。
//!
//! - 只要出现任何 `Authorization` 头（即使为空、非 UTF-8、重复或 scheme 非法），
//!   就必须是唯一且合法的 `Bearer <token>`，校验失败直接 401，绝不回退 `?token=`。
//! - 仅当完全没有 `Authorization` 头且提取器类型允许（`ALLOW_QUERY = true`，只用于
//!   `/api/items/{id}/cover` 与 `/api/items/{id}/file/{ino}`）时才接受唯一的
//!   `?token=<token>`；重复/冲突/空 token 一律 fail closed。
//! - 令牌校验统一委托 [`AbsSessionRepo::authenticate`]（已检查过期时间、用户激活
//!   状态与 `token_version` 匹配）。

use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue};
use omni_storage::AuthenticatedAbsSession;

use crate::AbsState;
use crate::error::AbsError;
use crate::util::query_values;

/// 已认证的 Audiobookshelf 请求上下文。
///
/// `ALLOW_QUERY` 为 `false` 时只接受 `Authorization: Bearer`；为 `true` 时在没有
/// `Authorization` 头的情况下额外接受唯一的 `?token=`（仅媒体加载端点使用）。
///
/// 手写 `Debug`：绝不打印 Bearer 令牌。
#[derive(Clone)]
pub(crate) struct AbsAuthContext<const ALLOW_QUERY: bool> {
    /// 通过校验的会话与用户快照。
    pub(crate) authenticated: AuthenticatedAbsSession,
    /// 本次请求携带的明文令牌（仅用于登出撤销，绝不记录/回显）。
    pub(crate) token: String,
}
impl<const ALLOW_QUERY: bool> std::fmt::Debug for AbsAuthContext<ALLOW_QUERY> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AbsAuthContext")
            .field("user_id", &self.authenticated.user.id)
            .finish_non_exhaustive()
    }
}

/// 仅接受 `Authorization: Bearer` 的常规认证上下文。
pub(crate) type AbsAuth = AbsAuthContext<false>;
/// 允许在缺少 `Authorization` 头时回退 `?token=` 的媒体认证上下文。
pub(crate) type AbsMediaAuth = AbsAuthContext<true>;

impl<const ALLOW_QUERY: bool> FromRequestParts<AbsState> for AbsAuthContext<ALLOW_QUERY> {
    type Rejection = AbsError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AbsState,
    ) -> Result<Self, Self::Rejection> {
        let token = match explicit_bearer(&parts.headers)? {
            Some(token) => token,
            None if ALLOW_QUERY => unique_query_token(parts.uri.query().unwrap_or_default())?,
            None => return Err(AbsError::Unauthorized),
        };
        let authenticated = state
            .sessions
            .authenticate(&token)
            .await
            .map_err(AbsError::Storage)?
            .ok_or(AbsError::Unauthorized)?;
        Ok(Self {
            authenticated,
            token,
        })
    }
}

/// 从显式 `Authorization` 头解析 Bearer 令牌。
///
/// 返回 `Ok(None)` 仅表示没有任何 `Authorization` 头；出现多个头、非 UTF-8、空值、
/// 非 Bearer scheme、空令牌或令牌内含空白字符均返回 [`AbsError::Unauthorized`]。
fn explicit_bearer(headers: &HeaderMap) -> Result<Option<String>, AbsError> {
    let values: Vec<&HeaderValue> = headers.get_all(header::AUTHORIZATION).iter().collect();
    if values.is_empty() {
        return Ok(None);
    }
    if values.len() != 1 {
        return Err(AbsError::Unauthorized);
    }
    let raw = values[0]
        .to_str()
        .map_err(|_| AbsError::Unauthorized)?
        .trim();
    let (scheme, rest) = raw.split_once(' ').ok_or(AbsError::Unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AbsError::Unauthorized);
    }
    let token = rest.trim();
    if token.is_empty()
        || token.len() > 512
        || token
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(AbsError::Unauthorized);
    }
    Ok(Some(token.to_owned()))
}

/// 解析唯一的 `?token=` 查询参数；缺失、重复或为空都 fail closed。
fn unique_query_token(query: &str) -> Result<String, AbsError> {
    let mut values = query_values(query, "token");
    if values.len() != 1 {
        return Err(AbsError::Unauthorized);
    }
    let token = values.remove(0);
    if token.is_empty()
        || token.len() > 512
        || token
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(AbsError::Unauthorized);
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers_with(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                header::AUTHORIZATION,
                HeaderValue::from_str(value).expect("header"),
            );
        }
        headers
    }

    #[test]
    fn explicit_bearer_accepts_only_a_single_valid_header() {
        assert_eq!(
            explicit_bearer(&headers_with(&["Bearer abc"])).expect("ok"),
            Some("abc".to_owned())
        );
        assert_eq!(
            explicit_bearer(&headers_with(&["bearer abc"])).expect("ok"),
            Some("abc".to_owned())
        );
        assert_eq!(explicit_bearer_empty(), None);
        // 重复头、空值、非 Bearer、空令牌、内嵌空白全部 fail closed。
        assert!(explicit_bearer(&headers_with(&["Bearer a", "Bearer a"])).is_err());
        assert!(explicit_bearer(&headers_with(&[""])).is_err());
        assert!(explicit_bearer(&headers_with(&["Basic abc"])).is_err());
        assert!(explicit_bearer(&headers_with(&["Bearer "])).is_err());
        assert!(explicit_bearer(&headers_with(&["Bearer a b"])).is_err());
        assert!(explicit_bearer(&headers_with(&["abc"])).is_err());
    }

    fn explicit_bearer_empty() -> Option<String> {
        explicit_bearer(&HeaderMap::new()).expect("ok")
    }

    #[test]
    fn query_token_requires_exactly_one_non_empty_value() {
        assert_eq!(
            unique_query_token("token=abc&x=1").expect("ok"),
            "abc".to_owned()
        );
        assert_eq!(unique_query_token("token=a%2Bb").expect("ok"), "a+b");
        assert!(unique_query_token("").is_err());
        assert!(unique_query_token("token=").is_err());
        assert!(unique_query_token("token=a&token=a").is_err());
        assert!(unique_query_token("token=a&token=b").is_err());
        assert!(unique_query_token("x=1").is_err());
    }
}
