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

/// 归一化请求路径：最多解码两次百分号编码、折叠重复斜杠并解析 `.`/`..` 段。
fn normalize_path(path: &str) -> String {
    let mut current = path.to_owned();
    for _ in 0..2 {
        match percent_encoding::percent_decode_str(&current).decode_utf8() {
            Ok(decoded) => {
                if decoded.as_ref() == current {
                    break;
                }
                current = decoded.into_owned();
            }
            Err(_) => break,
        }
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in current.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", segments.join("/"))
    }
}

fn matches_reserved_prefix(path: &str, prefix: &str) -> bool {
    if path.len() == prefix.len() {
        return path.eq_ignore_ascii_case(prefix);
    }
    path.len() > prefix.len()
        && path.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        && path.as_bytes()[prefix.len()] == b'/'
}

/// 判断路径是否属于必须保持 JSON 404 契约的 API 或健康检查命名空间。
fn is_reserved_path(path: &str, api_prefix: &str) -> bool {
    let normalized = normalize_path(path);
    let prefix = normalize_path(api_prefix);
    [prefix.as_str(), "/api", "/health"]
        .into_iter()
        .any(|reserved| matches_reserved_prefix(&normalized, reserved))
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
    if is_reserved_path(path, api_prefix) {
        return error::route_not_found().await.into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return error::route_not_found().await.into_response();
    }

    #[cfg(not(omni_embed_ui))]
    {
        // 未嵌入构建中仍引用依赖，避免 Cargo `unused_dependencies` 警告。
        use rust_embed as _;

        let _ = (&method, &headers, api_prefix);
        error::route_not_found().await.into_response()
    }

    #[cfg(omni_embed_ui)]
    {
        embedded::serve(path, &method, &headers, api_prefix).await
    }
}

#[cfg(omni_embed_ui)]
mod embedded {
    use std::path::Path;

    use axum::body::Body;
    use axum::http::header::{
        CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG,
        REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
    };
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
    use axum::response::{IntoResponse, Response};
    use rust_embed::RustEmbed;
    use sha2::{Digest, Sha256};

    use crate::error;
    use crate::etag::if_none_match_matches;

    /// 编译进二进制的 `web/dist/` 静态资源集合。
    #[derive(RustEmbed)]
    #[folder = "../../web/dist"]
    struct EmbeddedWebUi;

    const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'; object-src 'none'";
    const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
    const DEFAULT_CACHE_CONTROL: &str = "public, max-age=3600";
    const INDEX_CACHE_CONTROL: &str = "no-cache";

    /// 处理已通过 API/health 与方法检查的 UI 请求。
    pub(super) async fn serve(
        path: &str,
        method: &Method,
        headers: &HeaderMap,
        api_prefix: &str,
    ) -> Response {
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
        // 归一化空段与 `.` 段，保证嵌入表与运行时文件系统使用同一个规范键，
        // Cache-Control 始终按实际命中的资源路径判定。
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
            return asset_response(&rel_path, file, is_head, headers, api_prefix);
        }

        let final_segment = rel_path.rsplit('/').next().unwrap_or(&rel_path);
        if rel_path == "assets" || rel_path.starts_with("assets/") || final_segment.contains('.') {
            return not_found().await;
        }
        let Some(index) = EmbeddedWebUi::get("index.html") else {
            return not_found().await;
        };
        asset_response("index.html", index, is_head, headers, api_prefix)
    }

    async fn not_found() -> Response {
        error::route_not_found().await.into_response()
    }

    fn asset_response(
        rel_path: &str,
        file: rust_embed::EmbeddedFile,
        is_head: bool,
        request_headers: &HeaderMap,
        api_prefix: &str,
    ) -> Response {
        let data = if rel_path == "index.html" {
            render_index_html(file.data.as_ref(), api_prefix)
        } else {
            file.data.into_owned()
        };
        let digest = Sha256::digest(&data);
        let etag = strong_etag(digest.as_slice());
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

        let content_length = data.len();
        let content_type = content_type_for(rel_path);
        let body = if is_head {
            Body::empty()
        } else {
            Body::from(data)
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

    /// 在 index.html 的 `</head>` 前注入 API 前缀 meta，避免任何内联脚本。
    fn render_index_html(index: &[u8], api_prefix: &str) -> Vec<u8> {
        let meta = format!(
            "<meta name=\"omni-api-prefix\" content=\"{}\">",
            escape_html_attribute(api_prefix)
        );
        let meta = meta.as_bytes();
        let mut rendered = Vec::with_capacity(index.len() + meta.len());
        let head_end = b"</head>";
        if let Some(position) = index
            .windows(head_end.len())
            .position(|window| window == head_end)
        {
            rendered.extend_from_slice(&index[..position]);
            rendered.extend_from_slice(meta);
            rendered.extend_from_slice(&index[position..]);
        } else {
            rendered.extend_from_slice(meta);
            rendered.extend_from_slice(index);
        }
        rendered
    }

    fn escape_html_attribute(value: &str) -> String {
        let mut escaped = String::with_capacity(value.len());
        for ch in value.chars() {
            match ch {
                '&' => escaped.push_str("&amp;"),
                '"' => escaped.push_str("&quot;"),
                '<' => escaped.push_str("&lt;"),
                '>' => escaped.push_str("&gt;"),
                '\'' => escaped.push_str("&#39;"),
                _ => escaped.push(ch),
            }
        }
        escaped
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

    /// 强 ETag：由内容 SHA-256 十六进制摘要构造的带引号字符串。
    fn strong_etag(hash: &[u8]) -> String {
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
}
