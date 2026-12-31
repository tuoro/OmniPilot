#![allow(missing_docs)]

//! Phase 7：真实进程指标与音乐封面只读端点集成测试。

mod common;

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, VARY};
use axum::http::{HeaderValue, Method, StatusCode};
use common::{Auth, Session, TestApp};
use serde_json::{Value, json};

const JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
];

async fn create_normal_user(app: &TestApp, admin: &Session, name: &str, password: &str) -> Session {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": name, "password": password})),
        )
        .await;
    assert_eq!(
        response.status,
        StatusCode::CREATED,
        "create user failed: {}",
        response.text()
    );
    app.login(name, password).await
}

/// 每个测试独立放宽音乐文件 I/O 并发上限，避免同二进制并行用例争用全局
/// `Semaphore(2)` 触发 `MusicError::Busy`（仅测试夹具；生产默认不变）。
async fn test_app(label: &str) -> TestApp {
    TestApp::new(label)
        .await
        .with_music_file_io_semaphore(Arc::new(tokio::sync::Semaphore::new(64)))
}

fn syncsafe_size(size: usize) -> [u8; 4] {
    [
        ((size >> 21) & 0x7F) as u8,
        ((size >> 14) & 0x7F) as u8,
        ((size >> 7) & 0x7F) as u8,
        (size & 0x7F) as u8,
    ]
}

fn id3v2_tag_with_front_cover(data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(0); // ISO-8859-1
    body.extend_from_slice(b"image/jpeg");
    body.push(0);
    body.push(3); // PictureType::CoverFront
    body.push(0); // empty description
    body.extend_from_slice(data);

    let mut frame = Vec::new();
    frame.extend_from_slice(b"APIC");
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&body);

    let mut tag = Vec::with_capacity(10 + frame.len());
    tag.extend_from_slice(b"ID3");
    tag.extend_from_slice(&[3, 0, 0]);
    tag.extend_from_slice(&syncsafe_size(frame.len()));
    tag.extend_from_slice(&frame);
    tag
}

fn write_wav(path: &Path, cover: Option<&[u8]>) {
    let sample_rate: u32 = 8_000;
    let samples: u32 = 8;
    let data_len = samples * 2;
    let mut chunks = Vec::new();
    chunks.extend_from_slice(b"fmt ");
    chunks.extend_from_slice(&16_u32.to_le_bytes());
    chunks.extend_from_slice(&1_u16.to_le_bytes());
    chunks.extend_from_slice(&1_u16.to_le_bytes());
    chunks.extend_from_slice(&sample_rate.to_le_bytes());
    chunks.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    chunks.extend_from_slice(&2_u16.to_le_bytes());
    chunks.extend_from_slice(&16_u16.to_le_bytes());
    chunks.extend_from_slice(b"data");
    chunks.extend_from_slice(&data_len.to_le_bytes());
    chunks.extend(std::iter::repeat_n(0_u8, data_len as usize));
    if let Some(cover) = cover {
        let tag = id3v2_tag_with_front_cover(cover);
        chunks.extend_from_slice(b"ID3 ");
        chunks.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        chunks.extend_from_slice(&tag);
        if tag.len() % 2 == 1 {
            chunks.push(0);
        }
    }

    let mut bytes = Vec::with_capacity(12 + chunks.len());
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(&chunks);
    std::fs::write(path, bytes).expect("write wav");
}

fn cover_url(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::new();
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("/api/v1/music/cover?path={encoded}")
}

#[tokio::test]
async fn system_metrics_requires_auth_rejects_extra_query_and_serves_users() {
    let app = test_app("phase7-metrics").await;
    let (admin, _) = app.bootstrap_admin("phase7-metrics").await;

    let unauth = app
        .request(Method::GET, "/api/v1/system/metrics", Auth::None, None)
        .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    assert_eq!(unauth.json()["code"], "unauthorized");

    let admin_response = app
        .request(
            Method::GET,
            "/api/v1/system/metrics",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_response.status, StatusCode::OK);
    let value = admin_response.json();
    assert_eq!(value.as_object().expect("object").len(), 3);
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    assert!(value["uptime_secs"].as_u64().is_some());
    if cfg!(target_os = "linux") {
        assert!(
            value["rss_bytes"].as_u64().is_some_and(|bytes| bytes > 0),
            "linux rss_bytes should be a positive integer: {value}"
        );
    } else {
        assert!(value["rss_bytes"].is_null(), "{value}");
    }

    let normal = create_normal_user(&app, &admin, "alice", "Passw0rd!phase7").await;
    let normal_response = app
        .request(
            Method::GET,
            "/api/v1/system/metrics",
            Auth::Bearer(&normal.access_token),
            None,
        )
        .await;
    assert_eq!(normal_response.status, StatusCode::OK);
    let normal_value = normal_response.json();
    assert_eq!(normal_value["version"], env!("CARGO_PKG_VERSION"));
    assert!(normal_value["uptime_secs"].as_u64().is_some());
    assert_eq!(
        normal_value["rss_bytes"].is_null(),
        cfg!(not(target_os = "linux"))
    );

    let cookie_response = app
        .request(
            Method::GET,
            "/api/v1/system/metrics",
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(
        cookie_response.status,
        StatusCode::UNAUTHORIZED,
        "resource cookie must not authenticate AuthUser endpoints"
    );

    for response in [&admin_response, &normal_response] {
        assert_eq!(
            response
                .headers
                .get(CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            response
                .headers
                .get(VARY)
                .and_then(|value| value.to_str().ok()),
            Some("Authorization, Cookie")
        );
    }

    let extra = app
        .request(
            Method::GET,
            "/api/v1/system/metrics?verbose=1",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(extra.status, StatusCode::UNPROCESSABLE_ENTITY);
    let extra_json = extra.json();
    assert_eq!(extra_json["code"], "validation_error");
    assert_eq!(
        extra_json["details"][0]["location"],
        json!(["query", "query"])
    );
}

#[tokio::test]
async fn music_cover_enforces_auth_and_superuser() {
    let app = test_app("phase7-cover-auth").await;
    let (admin, api_key) = app.bootstrap_admin("phase7-cover-auth").await;
    let cover_path = app._dir.path.join("cover.wav");
    write_wav(&cover_path, Some(JPEG));
    let url = cover_url(&cover_path);

    let unauth = app.request(Method::GET, &url, Auth::None, None).await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    assert_eq!(unauth.json()["code"], "unauthorized");

    let normal = create_normal_user(&app, &admin, "bob", "Passw0rd!phase7").await;
    let normal_bearer = app
        .request(Method::GET, &url, Auth::Bearer(&normal.access_token), None)
        .await;
    assert_eq!(normal_bearer.status, StatusCode::FORBIDDEN);
    let normal_json = normal_bearer.json();
    assert_eq!(normal_json["code"], "forbidden");
    assert_eq!(normal_json["message"], "仅管理员可访问音乐库封面");

    let normal_cookie = app
        .request(Method::GET, &url, Auth::Cookie(&normal.cookie), None)
        .await;
    assert_eq!(normal_cookie.status, StatusCode::FORBIDDEN);

    let admin_bearer = app
        .request(Method::GET, &url, Auth::Bearer(&admin.access_token), None)
        .await;
    assert_eq!(admin_bearer.status, StatusCode::OK);
    assert_eq!(admin_bearer.bytes, JPEG);

    let admin_cookie = app
        .request(Method::GET, &url, Auth::Cookie(&admin.cookie), None)
        .await;
    assert_eq!(admin_cookie.status, StatusCode::OK);
    assert_eq!(admin_cookie.bytes, JPEG);

    // 显式 Bearer 无效时必须 fail-closed，不能回退到有效资源 Cookie。
    let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Bearer invalid"));
    let invalid_bearer = app.execute(request).await;
    assert_eq!(invalid_bearer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(invalid_bearer.json()["code"], "unauthorized");

    // 资源端点不接受 X-API-Key：合法、非法、重复、非 UTF-8 任意形态都必须 401，
    // 绝不静默回退到有效 Cookie 或 Bearer。
    let valid_key_with_cookie = {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "x-api-key",
            HeaderValue::from_str(&api_key).expect("api key header"),
        );
        app.execute(request).await
    };
    assert_eq!(valid_key_with_cookie.status, StatusCode::UNAUTHORIZED);

    let invalid_key_with_cookie = {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request
            .headers_mut()
            .insert("x-api-key", HeaderValue::from_static("wrong-key"));
        app.execute(request).await
    };
    assert_eq!(invalid_key_with_cookie.status, StatusCode::UNAUTHORIZED);

    let duplicate_key_with_cookie = {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "x-api-key",
            HeaderValue::from_str(&api_key).expect("api key header"),
        );
        request
            .headers_mut()
            .append("x-api-key", HeaderValue::from_static("wrong-key"));
        app.execute(request).await
    };
    assert_eq!(duplicate_key_with_cookie.status, StatusCode::UNAUTHORIZED);

    let non_utf8_key_with_cookie = {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "x-api-key",
            HeaderValue::from_bytes(&[0xff, 0xfe]).expect("opaque header"),
        );
        app.execute(request).await
    };
    assert_eq!(non_utf8_key_with_cookie.status, StatusCode::UNAUTHORIZED);

    let valid_key_only = app
        .request(Method::GET, &url, Auth::ApiKey(&api_key), None)
        .await;
    assert_eq!(valid_key_only.status, StatusCode::UNAUTHORIZED);

    let valid_key_with_bearer = {
        let mut request =
            app.build_request(Method::GET, &url, Auth::Bearer(&admin.access_token), None);
        request.headers_mut().insert(
            "x-api-key",
            HeaderValue::from_str(&api_key).expect("api key header"),
        );
        app.execute(request).await
    };
    assert_eq!(valid_key_with_bearer.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn music_cover_sets_security_headers_and_supports_etag_304() {
    let app = test_app("phase7-cover-headers").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-headers").await;
    let cover_path = app._dir.path.join("headers.wav");
    write_wav(&cover_path, Some(JPEG));
    let url = cover_url(&cover_path);

    let response = app
        .request(Method::GET, &url, Auth::Cookie(&admin.cookie), None)
        .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.bytes, JPEG);
    assert_eq!(
        response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        response
            .headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        response
            .headers
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        response
            .headers
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("private, no-cache")
    );
    assert_eq!(
        response
            .headers
            .get(VARY)
            .and_then(|value| value.to_str().ok()),
        Some("Authorization, Cookie")
    );
    let etag = response
        .headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .expect("etag present")
        .to_owned();
    assert_eq!(etag.len(), 34, "quoted 16-byte sha256 hex: {etag}");
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    assert!(
        etag[1..33]
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    );

    for candidate in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", W/{etag}"),
        format!("\"other,with,comma\", W/{etag}"),
    ] {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&candidate).expect("if-none-match header"),
        );
        let not_modified = app.execute(request).await;
        assert_eq!(
            not_modified.status,
            StatusCode::NOT_MODIFIED,
            "candidate {candidate}"
        );
        assert!(not_modified.bytes.is_empty());
        assert_eq!(
            not_modified
                .headers
                .get(ETAG)
                .and_then(|value| value.to_str().ok()),
            Some(etag.as_str())
        );
        assert_eq!(
            not_modified
                .headers
                .get(CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("private, no-cache")
        );
        assert_eq!(
            not_modified
                .headers
                .get(VARY)
                .and_then(|value| value.to_str().ok()),
            Some("Authorization, Cookie")
        );
        assert!(not_modified.headers.get(CONTENT_TYPE).is_none());
    }

    let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
    request
        .headers_mut()
        .insert(IF_NONE_MATCH, HeaderValue::from_static("\"mismatch\""));
    let fresh = app.execute(request).await;
    assert_eq!(fresh.status, StatusCode::OK);
    assert_eq!(fresh.bytes, JPEG);

    for malformed in [
        format!("garbage, {etag}"),
        format!("{etag} garbage"),
        format!("W/{etag} trailing"),
        format!("\"unterminated,{etag}"),
        format!("{etag}, {}", " ".repeat(4096)),
    ] {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&malformed).expect("if-none-match header"),
        );
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "malformed If-None-Match must not produce 304: {malformed:?}"
        );
        assert_eq!(response.bytes, JPEG);
    }
}

#[tokio::test]
async fn music_cover_rejects_oversized_and_unsupported_cover() {
    let app = test_app("phase7-cover-invalid").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-invalid").await;

    let mut oversized_image = vec![0xFF, 0xD8, 0xFF, 0xE0];
    oversized_image.resize(omni_music::MAX_COVER_BYTES + 1, 0x11);
    let oversized_path = app._dir.path.join("oversized.wav");
    write_wav(&oversized_path, Some(&oversized_image));
    let oversized = app
        .request(
            Method::GET,
            &cover_url(&oversized_path),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(oversized.status, StatusCode::UNPROCESSABLE_ENTITY);
    let oversized_json = oversized.json();
    assert_eq!(oversized_json["code"], "validation_error");
    assert_eq!(
        oversized_json["details"][0]["location"],
        json!(["query", "path"])
    );
    assert!(
        oversized_json["details"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("exceeds")),
        "unexpected oversized response: {oversized_json}"
    );

    let unsupported_path = app._dir.path.join("unsupported.wav");
    write_wav(
        &unsupported_path,
        Some(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
    );
    let unsupported = app
        .request(
            Method::GET,
            &cover_url(&unsupported_path),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(unsupported.status, StatusCode::NOT_FOUND);
    let unsupported_json = unsupported.json();
    assert_eq!(unsupported_json["code"], "not_found");
    assert_eq!(unsupported_json["message"], "不支持的封面格式");
}

#[tokio::test]
async fn music_cover_rejects_cross_site_fetch_site_and_allows_same_origin_or_none() {
    let app = test_app("phase7-cover-cross-site").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-cross-site").await;
    let cover_path = app._dir.path.join("cross-site.wav");
    write_wav(&cover_path, Some(JPEG));
    let url = cover_url(&cover_path);

    for value in [
        "cross-site",
        "Cross-Site",
        "CROSS-SITE",
        "same-site",
        "Same-Site",
    ] {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "sec-fetch-site",
            HeaderValue::from_str(value).expect("sec-fetch-site header"),
        );
        let response = app.execute(request).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "value {value:?}");
        assert_eq!(response.json()["code"], "forbidden");
    }

    for value in ["same-origin", "none"] {
        let mut request = app.build_request(Method::GET, &url, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "sec-fetch-site",
            HeaderValue::from_str(value).expect("sec-fetch-site header"),
        );
        let response = app.execute(request).await;
        assert_eq!(response.status, StatusCode::OK, "value {value:?}");
        assert_eq!(response.bytes, JPEG);
    }

    // 显式 Bearer 认证不依赖 Cookie，不受 Sec-Fetch-Site 限制。
    let mut bearer_request =
        app.build_request(Method::GET, &url, Auth::Bearer(&admin.access_token), None);
    bearer_request
        .headers_mut()
        .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
    let bearer_response = app.execute(bearer_request).await;
    assert_eq!(bearer_response.status, StatusCode::OK);
    assert_eq!(bearer_response.bytes, JPEG);
}

#[tokio::test]
async fn music_cover_rejects_unc_and_device_paths() {
    let app = test_app("phase7-cover-unc").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-unc").await;

    for raw in [
        r"\\attacker\share\x.wav",
        "//attacker/share/x.wav",
        r"\\?\UNC\a\b\x.wav",
    ] {
        let url = cover_url(Path::new(raw));
        let response = app
            .request(Method::GET, &url, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY, "{raw}");
        let value = response.json();
        assert_eq!(value["code"], "validation_error");
        assert_eq!(value["details"][0]["location"], json!(["query", "path"]));
    }
}

#[tokio::test]
async fn music_cover_rejects_missing_invalid_path_unknown_query_and_no_cover() {
    let app = test_app("phase7-cover-errors").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-errors").await;

    let plain = app._dir.path.join("plain.wav");
    write_wav(&plain, None);
    let no_cover = app
        .request(
            Method::GET,
            &cover_url(&plain),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(no_cover.status, StatusCode::NOT_FOUND);
    assert_eq!(no_cover.json()["code"], "not_found");

    for invalid_path in ["%20%20", "%00", "%0A", "a%0A", "a%00b", "a%09"] {
        let invalid = app
            .request(
                Method::GET,
                &format!("/api/v1/music/cover?path={invalid_path}"),
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        assert_eq!(
            invalid.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid path {invalid_path}"
        );
        let value: Value = invalid.json();
        assert_eq!(value["code"], "validation_error");
        assert_eq!(value["details"][0]["location"], json!(["query", "path"]));
    }

    let long_path = "a".repeat(4097);
    let too_long = app
        .request(
            Method::GET,
            &format!("/api/v1/music/cover?path={long_path}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(too_long.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        too_long.json()["details"][0]["location"],
        json!(["query", "path"])
    );

    // 长度/控制字符必须在 trim 之前基于原始输入校验：4096 个前导空格 + 1 个字符
    // 与 "a\n" 均不能被 trim 后放行。
    let padded_long = format!("{}a", "%20".repeat(4096));
    let padded = app
        .request(
            Method::GET,
            &format!("/api/v1/music/cover?path={padded_long}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(padded.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        padded.json()["details"][0]["location"],
        json!(["query", "path"])
    );

    let cover_path = app._dir.path.join("unknown.wav");
    write_wav(&cover_path, Some(JPEG));
    let unknown = app
        .request(
            Method::GET,
            &format!("{}&extra=1", cover_url(&cover_path)),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);
    let unknown_json = unknown.json();
    assert_eq!(unknown_json["code"], "validation_error");
    assert_eq!(
        unknown_json["details"][0]["location"],
        json!(["query", "query"])
    );

    let missing = app
        .request(
            Method::GET,
            "/api/v1/music/cover",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn music_cover_accepts_two_mib_cover_and_rejects_over_limit() {
    let app = test_app("phase7-cover-limit").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-limit").await;

    let mut image = vec![0xFF, 0xD8, 0xFF, 0xE0];
    image.resize(omni_music::MAX_COVER_BYTES, 0x11);
    let path = app._dir.path.join("max-cover.wav");
    write_wav(&path, Some(&image));
    let response = app
        .request(
            Method::GET,
            &cover_url(&path),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.bytes.len(), omni_music::MAX_COVER_BYTES);
    assert_eq!(response.bytes, image);
    assert_eq!(
        response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("image/jpeg")
    );

    image.push(0x11);
    let over_path = app._dir.path.join("over-cover.wav");
    write_wav(&over_path, Some(&image));
    let over = app
        .request(
            Method::GET,
            &cover_url(&over_path),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(over.status, StatusCode::UNPROCESSABLE_ENTITY);
    let over_json = over.json();
    assert_eq!(over_json["code"], "validation_error");
    assert!(
        over_json["details"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("exceeds")),
        "unexpected oversized response: {over_json}"
    );
}

#[tokio::test]
async fn music_cover_hides_tag_and_io_details_behind_generic_message() {
    let app = test_app("phase7-cover-hidden-error").await;
    let (admin, _) = app.bootstrap_admin("phase7-cover-hidden-error").await;
    let bad_path = app._dir.path.join("bad.wav");
    std::fs::write(&bad_path, b"definitely not a wav").expect("write malformed wav");

    let response = app
        .request(
            Method::GET,
            &cover_url(&bad_path),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    let value = response.json();
    assert_eq!(value["code"], "music_error");
    assert_eq!(value["message"], "读取音频封面失败");
    assert!(
        !value.to_string().contains("unsupported audio container"),
        "tag detail leaked: {value}"
    );
}
