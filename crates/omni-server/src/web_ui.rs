//! 内置 Web UI 的静态资源与 SPA history fallback。
//!
//! 仅处理未命中既有路由的请求：API/health 路径、非 `GET`/`HEAD` 方法一律返回
//! 统一 404 JSON。当构建期探测到 `web/dist/index.html` 时，精确资源优先返回；
//! 缺失的静态资源（`assets/` 前缀或末段含 `.`）返回 404；其余路径回退到
//! `index.html` 以支持 Vue Router history 模式。

use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::{IntoResponse, Response};

use crate::error;
use crate::state::AppState;

/// 判断路径是否属于必须保持 JSON 404 契约的 API 或健康检查命名空间。
fn is_reserved_path(path: &str, api_prefix: &str, api_prefix_slash: &str) -> bool {
    path == api_prefix
        || path.starts_with(api_prefix_slash)
        || path == "/api"
        || path.starts_with("/api/")
        || path == "/health"
        || path.starts_with("/health/")
}

/// 未命中路由时的统一 fallback 处理器。
pub(crate) async fn fallback_handler(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path();
    let api_prefix = state.security.api_prefix.trim_end_matches('/');
    let api_prefix_slash = format!("{api_prefix}/");
    if is_reserved_path(path, api_prefix, &api_prefix_slash) {
        return error::route_not_found().await.into_response();
    }
    // 百分号编码的等价路径（如 `/api%2fv1/...`、`/%61pi/...`）同样视为保留命名空间。
    if let Ok(decoded) = percent_encoding::percent_decode_str(path).decode_utf8() {
        if is_reserved_path(decoded.as_ref(), api_prefix, &api_prefix_slash) {
            return error::route_not_found().await.into_response();
        }
    }
    if method != Method::GET && method != Method::HEAD {
        return error::route_not_found().await.into_response();
    }

    #[cfg(not(omni_embed_ui))]
    {
        // 未嵌入构建中仍引用依赖，避免 Cargo `unused_dependencies` 警告。
        use rust_embed as _;

        let _ = (&method, &headers);
        error::route_not_found().await.into_response()
    }

    #[cfg(omni_embed_ui)]
    {
        embedded::serve(path, &method, &headers).await
    }
}

#[cfg(omni_embed_ui)]
mod embedded {
    use std::path::Path;

    use axum::body::Body;
    use axum::http::header::{
        CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
        REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
    };
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
    use axum::response::{IntoResponse, Response};
    use rust_embed::RustEmbed;

    use crate::error;

    /// 编译进二进制的 `web/dist/` 静态资源集合。
    #[derive(RustEmbed)]
    #[folder = "../../web/dist"]
    struct EmbeddedWebUi;

    const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'; object-src 'none'";
    const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
    const DEFAULT_CACHE_CONTROL: &str = "public, max-age=3600";
    const INDEX_CACHE_CONTROL: &str = "no-cache";

    /// 处理已通过 API/health 与方法检查的 UI 请求。
    pub(super) async fn serve(path: &str, method: &Method, headers: &HeaderMap) -> Response {
        let Ok(decoded) = percent_encoding::percent_decode_str(path).decode_utf8() else {
            return not_found().await;
        };
        let decoded = decoded.as_ref();
        if decoded.contains('\\')
            || decoded.contains('\0')
            || decoded.split('/').any(|segment| segment == "..")
        {
            return not_found().await;
        }
        // 归一化空段与 `.` 段，保证嵌入表（release）与运行时文件系统（debug）
        // 使用同一个规范键，Cache-Control 始终按实际命中的资源路径判定。
        let mut rel_path = String::with_capacity(decoded.len());
        for segment in decoded.split('/') {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if !rel_path.is_empty() {
                rel_path.push('/');
            }
            rel_path.push_str(segment);
        }
        if rel_path.is_empty() {
            rel_path.push_str("index.html");
        }
        let is_head = method == Method::HEAD;

        if let Some(file) = EmbeddedWebUi::get(&rel_path) {
            return asset_response(&rel_path, file, is_head, headers);
        }

        let final_segment = rel_path.rsplit('/').next().unwrap_or(&rel_path);
        if rel_path == "assets" || rel_path.starts_with("assets/") || final_segment.contains('.') {
            return not_found().await;
        }
        let Some(index) = EmbeddedWebUi::get("index.html") else {
            return not_found().await;
        };
        asset_response("index.html", index, is_head, headers)
    }

    async fn not_found() -> Response {
        error::route_not_found().await.into_response()
    }

    fn asset_response(
        rel_path: &str,
        file: rust_embed::EmbeddedFile,
        is_head: bool,
        request_headers: &HeaderMap,
    ) -> Response {
        let etag = strong_etag(&file.metadata.sha256_hash());
        let cache_control = cache_control_for(rel_path);

        if if_none_match_matches(request_headers, &etag) {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            let headers = response.headers_mut();
            apply_security_headers(headers);
            headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
            insert_str_header(headers, ETAG, &etag);
            return response;
        }

        let content_length = file.data.len();
        let content_type = content_type_for(rel_path);
        let body = if is_head {
            Body::empty()
        } else {
            Body::from(file.data)
        };
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::OK;
        let headers = response.headers_mut();
        apply_security_headers(headers);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
        insert_str_header(headers, ETAG, &etag);
        insert_str_header(headers, CONTENT_LENGTH, &content_length.to_string());
        response
    }

    fn apply_security_headers(headers: &mut HeaderMap) {
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
        headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
        headers.insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CONTENT_SECURITY_POLICY_VALUE),
        );
    }

    fn insert_str_header(headers: &mut HeaderMap, name: HeaderName, value: &str) {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    }

    /// 强 ETag：由文件 SHA-256 十六进制摘要构造的带引号字符串。
    fn strong_etag(hash: &[u8; 32]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut etag = String::with_capacity(66);
        etag.push('"');
        for byte in hash {
            etag.push(HEX[(byte >> 4) as usize] as char);
            etag.push(HEX[(byte & 0x0f) as usize] as char);
        }
        etag.push('"');
        etag
    }

    fn cache_control_for(rel_path: &str) -> &'static str {
        if rel_path.starts_with("assets/") {
            IMMUTABLE_CACHE_CONTROL
        } else if rel_path == "index.html" {
            INDEX_CACHE_CONTROL
        } else {
            DEFAULT_CACHE_CONTROL
        }
    }

    fn content_type_for(rel_path: &str) -> &'static str {
        let extension = Path::new(rel_path)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "html" => "text/html; charset=utf-8",
            "js" | "mjs" => "text/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "woff2" => "font/woff2",
            "woff" => "font/woff",
            "ico" => "image/x-icon",
            "json" => "application/json; charset=utf-8",
            "webmanifest" => "application/manifest+json; charset=utf-8",
            "txt" => "text/plain; charset=utf-8",
            _ => "application/octet-stream",
        }
    }

    /// RFC 9110 `If-None-Match` 的 quote-aware 弱比较。
    fn if_none_match_matches(headers: &HeaderMap, current_etag: &str) -> bool {
        for value in headers.get_all(IF_NONE_MATCH).iter() {
            let Ok(value) = value.to_str() else {
                continue;
            };
            for candidate in split_etag_list(value) {
                let candidate = candidate.trim();
                if candidate == "*" {
                    return true;
                }
                let candidate = candidate.strip_prefix("W/").unwrap_or(candidate);
                if candidate == current_etag {
                    return true;
                }
            }
        }
        false
    }

    /// 按未处于引号内的逗号切分实体标签列表。
    fn split_etag_list(value: &str) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut in_quotes = false;
        for (index, ch) in value.char_indices() {
            match ch {
                '"' => in_quotes = !in_quotes,
                ',' if !in_quotes => {
                    parts.push(&value[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        parts.push(&value[start..]);
        parts
    }
}
