#![allow(missing_docs)]

//! Phase 7 Decision 2A：内置 Web UI 静态资源、SPA fallback 与安全边界集成测试。

mod common;

use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use common::{Auth, TestApp};

#[tokio::test]
async fn api_and_health_routes_remain_strict_json_404() {
    let app = TestApp::new("web-ui-api-contract").await;
    let cases = [
        (Method::GET, "/api/v1/does-not-exist"),
        (Method::GET, "/api/anything"),
        (Method::GET, "/health/unknown"),
        (Method::GET, "/api"),
        (Method::GET, "/health"),
        (Method::GET, "/api%2fv1/users/me"),
        (Method::GET, "/health%2Flive"),
        (Method::GET, "/%61pi/v1/users/me"),
        (Method::GET, "/API/v1/does-not-exist"),
        (Method::GET, "//api/v1/does-not-exist"),
        (Method::GET, "/./api/v1/x"),
        (Method::GET, "/api%252fv1/does-not-exist"),
        (Method::POST, "/search"),
        (Method::DELETE, "/"),
        (Method::PUT, "/assets/index-missing.js"),
    ];
    for (method, path) in cases {
        let response = app.request(method, path, Auth::None, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
        let content_type = response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(
            content_type.starts_with("application/json"),
            "{path} must return JSON, got {content_type}"
        );
        let body = response.json();
        assert_eq!(body["code"], "route_not_found", "{path}");
        assert!(body["message"].is_string(), "{path}");
        assert!(body.get("success").is_none(), "{path}");
        assert!(body.get("data").is_none(), "{path}");
        assert!(
            response.headers.get("content-security-policy").is_none(),
            "{path} must not receive UI security headers"
        );
    }
}

#[tokio::test]
async fn missing_static_and_traversal_paths_never_serve_html_or_leak_files() {
    let app = TestApp::new("web-ui-traversal").await;
    for path in [
        "/assets/nonexistent.js",
        "/assets/nonexistent",
        "/assets",
        "/assets/",
        "/assets//",
        "/missing.png",
        "/favicon.ico",
        "/robots.txt",
        "/foo/bar.png",
        "/..%2fCargo.toml",
        "/..%2fsearch",
        "/foo/..",
        "/..%5csearch",
        "/assets/../../Cargo.toml",
        "/assets/%2e%2e/%2e%2e/Cargo.toml",
        "/..%5cCargo.toml",
        "/%00",
    ] {
        let response = app.request(Method::GET, path, Auth::None, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
        let text = response.text();
        assert!(
            !text.contains("<div id=\"app\""),
            "{path} must never fall back to index.html"
        );
        assert!(
            !text.contains("[package]"),
            "{path} must never leak Cargo.toml"
        );
        assert!(
            !text.contains("omni-server"),
            "{path} must never leak repository files"
        );
        let content_type = response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(
            content_type.starts_with("application/json"),
            "{path} must return the JSON 404 contract, got {content_type}"
        );
    }
}

#[cfg(not(omni_embed_ui))]
#[tokio::test]
async fn without_embedded_ui_spa_and_asset_paths_return_json_404() {
    let app = TestApp::new("web-ui-no-embed").await;
    for path in ["/", "/search", "/index.html", "/assets/nonexistent.js"] {
        let response = app.request(Method::GET, path, Auth::None, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(response.json()["code"], "route_not_found", "{path}");
    }
    let head = app.request(Method::HEAD, "/", Auth::None, None).await;
    assert_eq!(head.status, StatusCode::NOT_FOUND);
}

#[cfg(omni_embed_ui)]
mod embedded_ui {
    use crate::common::{Auth, HttpResponse, TempDir, TestApp};
    use axum::http::header::{IF_NONE_MATCH, SET_COOKIE};
    use axum::http::{HeaderValue, Method, StatusCode};
    use omni_core::{AppConfig, TrustedProxies};
    use sha2::{Digest, Sha256};

    const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https:; font-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'; object-src 'none'";
    const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";

    fn header<'a>(response: &'a HttpResponse, name: &str) -> &'a str {
        response
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_else(|| panic!("response is missing header {name}"))
    }

    fn assert_security_headers(response: &HttpResponse, context: &str) {
        assert_eq!(
            header(response, "x-content-type-options"),
            "nosniff",
            "{context}"
        );
        assert_eq!(header(response, "x-frame-options"), "DENY", "{context}");
        assert_eq!(
            header(response, "referrer-policy"),
            "no-referrer",
            "{context}"
        );
        assert_eq!(
            header(response, "content-security-policy"),
            CSP,
            "{context}"
        );
    }

    fn extract_asset_path(html: &str, extension: &str) -> String {
        for (index, _) in html.match_indices("/assets/index-") {
            let rest = &html[index..];
            let end = rest.find('"').unwrap_or(rest.len());
            let candidate = &rest[..end];
            if candidate.ends_with(extension) {
                return candidate.to_owned();
            }
        }
        panic!("index.html does not reference an /assets/index-*{extension} asset");
    }

    fn sha256_etag(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = Sha256::digest(bytes);
        let mut etag = String::with_capacity(66);
        etag.push('"');
        for &byte in digest.as_slice() {
            etag.push(HEX[(byte >> 4) as usize] as char);
            etag.push(HEX[(byte & 0x0f) as usize] as char);
        }
        etag.push('"');
        etag
    }

    async fn app_with_api_prefix(label: &str, api_prefix: &str) -> TestApp {
        let dir = TempDir::new(label);
        let config = AppConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir: dir.path.clone(),
            api_prefix: api_prefix.to_owned(),
            db_url: None,
            secret_key: Some("custom-prefix-auth-secret-key-0123456789abcdef".to_owned()),
            resource_secret_key: Some(
                "custom-prefix-resource-secret-key-0123456789abcdef".to_owned(),
            ),
            vault_key: Some("custom-prefix-vault-secret-key-0123456789abcdef".to_owned()),
            api_token: None,
            access_token_expire_minutes: 60,
            resource_token_expire_seconds: 90,
            config_cache_max_capacity: 128,
            trusted_proxies: TrustedProxies::empty(),
            ..AppConfig::default()
        };
        let state = omni_server::init_state(config)
            .await
            .expect("custom prefix state initializes");
        let app = omni_server::build_app(state.clone());
        TestApp {
            state,
            app,
            _dir: dir,
        }
    }

    async fn request_with_if_none_match(
        app: &TestApp,
        method: Method,
        path: &str,
        value: &str,
    ) -> HttpResponse {
        let mut request = app.build_request(method, path, Auth::None, None);
        request.headers_mut().insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(value).expect("if-none-match value is valid"),
        );
        app.execute(request).await
    }

    #[tokio::test]
    async fn root_serves_index_html_with_security_headers() {
        let app = TestApp::new("web-ui-root").await;
        let response = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            header(&response, "content-type"),
            "text/html; charset=utf-8"
        );
        assert_eq!(header(&response, "cache-control"), "no-cache");
        assert_security_headers(&response, "GET /");
        let body = response.text();
        assert!(
            body.contains("<div id=\"app\""),
            "GET / must serve the Vue index.html"
        );
        assert!(
            body.contains("<meta name=\"omni-api-prefix\" content=\"/api/v1\">"),
            "GET / must expose the normalized default API prefix"
        );
        assert_eq!(
            header(&response, "content-length")
                .parse::<usize>()
                .expect("content-length is numeric"),
            response.bytes.len()
        );
        let etag = header(&response, "etag");
        assert!(
            etag.starts_with('"') && etag.ends_with('"') && etag.len() == 66,
            "strong quoted sha256 etag expected, got {etag}"
        );
        assert_eq!(
            etag,
            sha256_etag(&response.bytes),
            "etag must derive from content"
        );
        assert!(response.headers.get(SET_COOKIE).is_none());

        let index_html = body;
        for path in ["/index.html", "/index.html/", "/./index.html", "/."] {
            let normalized = app.request(Method::GET, path, Auth::None, None).await;
            assert_eq!(normalized.status, StatusCode::OK, "{path}");
            assert_eq!(
                header(&normalized, "content-type"),
                "text/html; charset=utf-8",
                "{path}"
            );
            assert_eq!(header(&normalized, "cache-control"), "no-cache", "{path}");
            assert_security_headers(&normalized, path);
            assert_eq!(normalized.text(), index_html, "{path}");
        }
    }

    #[tokio::test]
    async fn head_requests_match_get_headers_with_empty_body() {
        let app = TestApp::new("web-ui-head").await;
        let get = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(get.status, StatusCode::OK);
        let head = app.request(Method::HEAD, "/", Auth::None, None).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.bytes.is_empty(), "HEAD / must not return a body");
        assert_eq!(
            header(&head, "content-length")
                .parse::<usize>()
                .expect("content-length is numeric"),
            get.bytes.len()
        );
        for name in [
            "content-type",
            "cache-control",
            "etag",
            "x-content-type-options",
            "x-frame-options",
            "referrer-policy",
            "content-security-policy",
        ] {
            assert_eq!(
                header(&head, name),
                header(&get, name),
                "HEAD / header {name}"
            );
        }
        assert_security_headers(&head, "HEAD /");
        assert!(head.headers.get(SET_COOKIE).is_none());

        let html = get.text();
        let js_path = extract_asset_path(&html, ".js");
        let get_asset = app.request(Method::GET, &js_path, Auth::None, None).await;
        assert_eq!(get_asset.status, StatusCode::OK);
        let head_asset = app.request(Method::HEAD, &js_path, Auth::None, None).await;
        assert_eq!(head_asset.status, StatusCode::OK);
        assert!(
            head_asset.bytes.is_empty(),
            "HEAD asset must not return a body"
        );
        assert_eq!(
            header(&head_asset, "content-length")
                .parse::<usize>()
                .expect("content-length is numeric"),
            get_asset.bytes.len()
        );
        assert_eq!(
            header(&head_asset, "content-type"),
            header(&get_asset, "content-type")
        );
        assert_eq!(
            header(&head_asset, "cache-control"),
            header(&get_asset, "cache-control")
        );
        assert_eq!(header(&head_asset, "etag"), header(&get_asset, "etag"));
    }

    #[tokio::test]
    async fn spa_history_routes_serve_index_html() {
        let app = TestApp::new("web-ui-spa").await;
        let index = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(index.status, StatusCode::OK);
        for path in [
            "/search",
            "/control",
            "/login",
            "/setup",
            "/music",
            "/track",
            "/transfer",
            "/search?q=hello&page=2",
        ] {
            let response = app.request(Method::GET, path, Auth::None, None).await;
            assert_eq!(response.status, StatusCode::OK, "{path}");
            assert_eq!(
                header(&response, "content-type"),
                "text/html; charset=utf-8",
                "{path}"
            );
            assert_eq!(header(&response, "cache-control"), "no-cache", "{path}");
            assert_security_headers(&response, path);
            assert_eq!(response.bytes, index.bytes, "{path} must serve index.html");
            assert!(response.headers.get(SET_COOKIE).is_none(), "{path}");
        }
    }

    #[tokio::test]
    async fn hashed_assets_are_immutable_and_never_receive_set_cookie() {
        let app = TestApp::new("web-ui-assets").await;
        let (admin, _) = app.bootstrap_admin("web-ui-assets").await;
        let index = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(index.status, StatusCode::OK);
        let html = index.text();
        let js_path = extract_asset_path(&html, ".js");
        let css_path = extract_asset_path(&html, ".css");
        let mut js_etag = String::new();

        for (path, expected_type) in [
            (js_path.as_str(), "text/javascript; charset=utf-8"),
            (css_path.as_str(), "text/css; charset=utf-8"),
        ] {
            let response = app
                .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
                .await;
            assert_eq!(response.status, StatusCode::OK, "{path}");
            assert_eq!(header(&response, "content-type"), expected_type, "{path}");
            assert_eq!(
                header(&response, "cache-control"),
                IMMUTABLE_CACHE,
                "{path}"
            );
            assert_security_headers(&response, path);
            let etag = header(&response, "etag");
            assert!(
                etag.starts_with('"') && etag.ends_with('"') && etag.len() == 66,
                "{path}: strong quoted sha256 etag expected, got {etag}"
            );
            assert_eq!(
                etag,
                sha256_etag(&response.bytes),
                "{path}: etag must derive from content"
            );
            assert!(
                response.headers.get(SET_COOKIE).is_none(),
                "{path} must never carry Set-Cookie even for authenticated requests"
            );
            assert!(!response.bytes.is_empty(), "{path} must return content");
            assert_eq!(
                header(&response, "content-length")
                    .parse::<usize>()
                    .expect("content-length is numeric"),
                response.bytes.len(),
                "{path}"
            );
            if path == js_path {
                js_etag = etag.to_owned();
            }
        }

        let js_name = js_path
            .strip_prefix("/assets/")
            .expect("hashed js asset lives under /assets/");
        for path in [
            format!("/./assets/{js_name}"),
            format!("/assets//{js_name}"),
        ] {
            let response = app
                .request(Method::GET, &path, Auth::Bearer(&admin.access_token), None)
                .await;
            assert_eq!(response.status, StatusCode::OK, "{path}");
            assert_eq!(
                header(&response, "content-type"),
                "text/javascript; charset=utf-8",
                "{path}"
            );
            assert_eq!(
                header(&response, "cache-control"),
                IMMUTABLE_CACHE,
                "{path}"
            );
            assert_eq!(header(&response, "etag"), js_etag.as_str(), "{path}");
            assert_security_headers(&response, &path);
            assert!(response.headers.get(SET_COOKIE).is_none(), "{path}");
        }

        let api = app
            .request(
                Method::GET,
                "/api/v1/users/me",
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        assert_eq!(api.status, StatusCode::OK);
        assert!(
            api.headers.get(SET_COOKIE).is_some(),
            "API bearer requests must still refresh the resource cookie"
        );

        for path in ["/", "/search"] {
            let response = app
                .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
                .await;
            assert_eq!(response.status, StatusCode::OK, "{path}");
            assert!(
                response.headers.get(SET_COOKIE).is_none(),
                "{path} must never carry Set-Cookie even for authenticated requests"
            );
        }
    }

    #[tokio::test]
    async fn non_asset_static_files_use_default_cache_and_mime() {
        let app = TestApp::new("web-ui-static").await;
        let manifest = app
            .request(Method::GET, "/manifest.webmanifest", Auth::None, None)
            .await;
        assert_eq!(manifest.status, StatusCode::OK);
        assert_eq!(
            header(&manifest, "content-type"),
            "application/manifest+json; charset=utf-8"
        );
        assert_eq!(header(&manifest, "cache-control"), "public, max-age=3600");
        assert_security_headers(&manifest, "/manifest.webmanifest");
        assert!(manifest.headers.get(SET_COOKIE).is_none());
    }

    #[tokio::test]
    async fn custom_api_prefix_is_respected() {
        let app = app_with_api_prefix("web-ui-custom-prefix", "/custom/api").await;
        for path in [
            "/custom/api",
            "/custom/api/does-not-exist",
            "/custom/api%2fdoes-not-exist",
            "/api/v1/users/me",
        ] {
            let response = app.request(Method::GET, path, Auth::None, None).await;
            assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
            let content_type = response
                .headers
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            assert!(
                content_type.starts_with("application/json"),
                "{path} must return JSON, got {content_type}"
            );
            assert_eq!(response.json()["code"], "route_not_found", "{path}");
        }

        for path in ["/", "/custom/route"] {
            let response = app.request(Method::GET, path, Auth::None, None).await;
            assert_eq!(response.status, StatusCode::OK, "{path}");
            assert_eq!(
                header(&response, "content-type"),
                "text/html; charset=utf-8",
                "{path}"
            );
            assert_eq!(header(&response, "cache-control"), "no-cache", "{path}");
            assert_security_headers(&response, path);
            let body = response.text();
            assert!(
                body.contains("<meta name=\"omni-api-prefix\" content=\"/custom/api\">"),
                "{path} must expose the configured API prefix"
            );
        }

        let get = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(get.status, StatusCode::OK);
        let head = app.request(Method::HEAD, "/", Auth::None, None).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.bytes.is_empty(), "HEAD / must not return a body");
        assert_eq!(
            header(&head, "content-length")
                .parse::<usize>()
                .expect("content-length is numeric"),
            get.bytes.len(),
            "HEAD / content-length must match the rendered index.html"
        );
        assert_eq!(header(&head, "etag"), header(&get, "etag"));
        assert_eq!(
            header(&get, "etag"),
            sha256_etag(&get.bytes),
            "custom prefix ETag must derive from the rendered index.html"
        );
    }

    #[tokio::test]
    async fn malformed_or_oversized_if_none_match_never_returns_304() {
        let app = TestApp::new("web-ui-etag-malformed").await;
        let index = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(index.status, StatusCode::OK);
        let etag = header(&index, "etag").to_owned();
        let malformed = format!("garbage,{etag}");
        for value in [malformed, format!("{etag} garbage"), format!("{etag},")] {
            let response = request_with_if_none_match(&app, Method::GET, "/", &value).await;
            assert_eq!(
                response.status,
                StatusCode::OK,
                "malformed If-None-Match must not match: {value}"
            );
        }

        let oversized = format!("{etag}, {}", " ".repeat(4096));
        assert!(oversized.len() > 4096);
        let response = request_with_if_none_match(&app, Method::GET, "/", &oversized).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "oversized If-None-Match must never return 304"
        );
    }

    #[tokio::test]
    async fn if_none_match_supports_strong_weak_lists_and_wildcard() {
        let app = TestApp::new("web-ui-etag").await;
        let index = app.request(Method::GET, "/", Auth::None, None).await;
        assert_eq!(index.status, StatusCode::OK);
        let index_etag = header(&index, "etag").to_owned();
        let html = index.text();
        let js_path = extract_asset_path(&html, ".js");
        let asset = app.request(Method::GET, &js_path, Auth::None, None).await;
        assert_eq!(asset.status, StatusCode::OK);
        let asset_etag = header(&asset, "etag").to_owned();

        for value in [
            asset_etag.clone(),
            format!("W/{asset_etag}"),
            format!("\"not,the-etag\", W/{asset_etag}"),
            "*".to_owned(),
        ] {
            let response = request_with_if_none_match(&app, Method::GET, &js_path, &value).await;
            assert_eq!(
                response.status,
                StatusCode::NOT_MODIFIED,
                "If-None-Match: {value}"
            );
            assert!(response.bytes.is_empty(), "304 must have an empty body");
            assert_eq!(header(&response, "etag"), asset_etag.as_str());
            assert_eq!(header(&response, "cache-control"), IMMUTABLE_CACHE);
            assert_security_headers(&response, "304 asset");
            assert!(response.headers.get(SET_COOKIE).is_none());
        }

        let mismatch =
            request_with_if_none_match(&app, Method::GET, &js_path, "\"not-the-etag\"").await;
        assert_eq!(mismatch.status, StatusCode::OK);
        assert_eq!(mismatch.bytes, asset.bytes);
        assert_eq!(header(&mismatch, "etag"), asset_etag.as_str());

        let head_matching =
            request_with_if_none_match(&app, Method::HEAD, &js_path, &asset_etag).await;
        assert_eq!(head_matching.status, StatusCode::NOT_MODIFIED);
        assert!(head_matching.bytes.is_empty());
        assert_eq!(header(&head_matching, "etag"), asset_etag.as_str());
        assert_eq!(header(&head_matching, "cache-control"), IMMUTABLE_CACHE);
        assert_security_headers(&head_matching, "304 HEAD asset");

        for path in ["/", "/search"] {
            let response = request_with_if_none_match(&app, Method::GET, path, &index_etag).await;
            assert_eq!(response.status, StatusCode::NOT_MODIFIED, "{path}");
            assert!(response.bytes.is_empty(), "{path} 304 must be empty");
            assert_eq!(header(&response, "etag"), index_etag.as_str(), "{path}");
            assert_eq!(header(&response, "cache-control"), "no-cache", "{path}");
            assert_security_headers(&response, "304 index");
            assert!(response.headers.get(SET_COOKIE).is_none(), "{path}");
        }
    }
}
