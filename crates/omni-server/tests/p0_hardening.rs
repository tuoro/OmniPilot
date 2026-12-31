//! P0 地基加固回归：token_version 原子撤销、登录限流/超长密码、自定义规则拒绝、
//! 站点变更驱逐与初始化用户名校验。

mod common;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use common::{Auth, TestApp};
use futures_util::future::join_all;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt as _;

async fn me_status(app: &TestApp, auth: Auth<'_>) -> StatusCode {
    app.request(Method::GET, "/api/v1/users/me", auth, None)
        .await
        .status
}

/// 资源 Cookie 只用于 SSE/封面等只读端点：认证通过后会因非法分页参数返回 422，
/// 被撤销/失效时返回 401。用于验证 token_version 撤销对资源 Cookie 同样生效。
async fn resource_cookie_status(app: &TestApp, auth: Auth<'_>) -> StatusCode {
    app.request(
        Method::GET,
        "/api/v1/search/title/stream?keyword=Fight&page_size=1",
        auth,
        None,
    )
    .await
    .status
}

#[tokio::test]
async fn token_version_revokes_old_tokens_on_sensitive_changes_and_logout() {
    let app = TestApp::new("p0-token-revocation").await;
    let (admin, _) = app.bootstrap_admin("p0-token-revocation").await;
    let admin_id = admin.user["id"].as_i64().expect("admin id");

    // 改密码：旧 Bearer 与旧 Cookie 立即 401。
    let changed = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{admin_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"password": "NewAdminPass123!"})),
        )
        .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.text());
    assert_eq!(
        me_status(&app, Auth::Bearer(&admin.access_token)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        resource_cookie_status(&app, Auth::Cookie(&admin.cookie)).await,
        StatusCode::UNAUTHORIZED
    );

    // logout：服务端撤销当前用户全部旧 Bearer 与旧 Cookie。
    let admin = app.login("admin", "NewAdminPass123!").await;
    let logout = app
        .request(
            Method::POST,
            "/api/v1/auth/logout",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    assert_eq!(
        me_status(&app, Auth::Bearer(&admin.access_token)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        resource_cookie_status(&app, Auth::Cookie(&admin.cookie)).await,
        StatusCode::UNAUTHORIZED
    );

    // 创建普通用户，验证停用再启用、改名再改回、升降权都不会让旧 token 复活。
    let admin = app.login("admin", "NewAdminPass123!").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "alice", "password": "AlicePass123!"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let alice_id = created.json()["id"].as_i64().expect("alice id");
    let alice = app.login("alice", "AlicePass123!").await;

    let deactivated = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{alice_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_active": false})),
        )
        .await;
    assert_eq!(deactivated.status, StatusCode::OK, "{}", deactivated.text());
    assert_eq!(
        me_status(&app, Auth::Bearer(&alice.access_token)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        resource_cookie_status(&app, Auth::Cookie(&alice.cookie)).await,
        StatusCode::UNAUTHORIZED
    );

    let reactivated = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{alice_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_active": true})),
        )
        .await;
    assert_eq!(reactivated.status, StatusCode::OK, "{}", reactivated.text());
    assert_eq!(
        me_status(&app, Auth::Bearer(&alice.access_token)).await,
        StatusCode::UNAUTHORIZED,
        "old token must not revive after reactivation"
    );

    let alice = app.login("alice", "AlicePass123!").await;
    let renamed = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{alice_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "alice-renamed"})),
        )
        .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.text());
    assert_eq!(
        me_status(&app, Auth::Bearer(&alice.access_token)).await,
        StatusCode::UNAUTHORIZED
    );
    let restored = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{alice_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "alice"})),
        )
        .await;
    assert_eq!(restored.status, StatusCode::OK, "{}", restored.text());
    assert_eq!(
        me_status(&app, Auth::Bearer(&alice.access_token)).await,
        StatusCode::UNAUTHORIZED,
        "old token must not revive after renaming back"
    );

    let alice = app.login("alice", "AlicePass123!").await;
    let promoted = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{alice_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_superuser": true})),
        )
        .await;
    assert_eq!(promoted.status, StatusCode::OK, "{}", promoted.text());
    assert_eq!(
        me_status(&app, Auth::Bearer(&alice.access_token)).await,
        StatusCode::UNAUTHORIZED
    );
    let alice = app.login("alice", "AlicePass123!").await;
    assert_eq!(
        me_status(&app, Auth::Bearer(&alice.access_token)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn overlong_password_is_rejected_before_argon2() {
    let app = TestApp::new("p0-long-password").await;
    let _ = app.bootstrap_admin("p0-long-password").await;
    let long_password = "x".repeat(129);
    let started = Instant::now();
    let response = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": long_password})),
        )
        .await;
    let elapsed = started.elapsed();
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    assert!(
        elapsed < Duration::from_millis(200),
        "overlong password must be rejected before Argon2: {elapsed:?}"
    );
}

#[tokio::test]
async fn initialization_rejects_control_characters_in_username() {
    let app = TestApp::new("p0-init-control").await;
    let response = app
        .initialize("bad\u{0007}name", "AdminPass123!", "api-key-control")
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response.json().get("code").is_some(),
        "error body must be structured JSON: {}",
        response.text()
    );
    let newline = app
        .initialize("bad\nname", "AdminPass123!", "api-key-control-2")
        .await;
    assert_eq!(newline.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn ip_flood_does_not_block_another_ip_and_returns_429() {
    let app = TestApp::new("p0-ip-flood").await;
    let _ = app.bootstrap_admin("p0-ip-flood").await;
    let flooding_ip = [203, 0, 113, 7];
    let legitimate_ip = [198, 51, 100, 9];
    for index in 0..30 {
        let response = app
            .request_from_ip(
                flooding_ip,
                Method::POST,
                "/api/v1/auth/login",
                Auth::None,
                Some(&json!({
                    "username": format!("spray-{index}"),
                    "password": "SprayPass123!"
                })),
            )
            .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }

    let flood_requests = (0..16).map(|index| {
        let app = &app;
        async move {
            app.request_from_ip(
                flooding_ip,
                Method::POST,
                "/api/v1/auth/login",
                Auth::None,
                Some(&json!({
                    "username": format!("flood-{index}"),
                    "password": "FloodPass123!"
                })),
            )
            .await
        }
    });
    let legitimate_body = json!({"username": "admin", "password": "AdminPass123!"});
    let legitimate = app.request_from_ip(
        legitimate_ip,
        Method::POST,
        "/api/v1/auth/login",
        Auth::None,
        Some(&legitimate_body),
    );
    let (flood_responses, legitimate_response) = tokio::join!(join_all(flood_requests), legitimate);
    for response in flood_responses {
        assert_eq!(
            response.status,
            StatusCode::TOO_MANY_REQUESTS,
            "flooding ip must be locked: {}",
            response.text()
        );
        assert_eq!(response.json()["code"], "rate_limited");
    }
    assert_eq!(
        legitimate_response.status,
        StatusCode::OK,
        "other ip must not be blocked: {}",
        legitimate_response.text()
    );
}

#[tokio::test]
async fn exploding_custom_word_rules_return_422_quickly() {
    let app = TestApp::new("p0-custom-rules").await;
    let (admin, _) = app.bootstrap_admin("p0-custom-rules").await;
    let encoded = "%28%28%3F%3Aa%3F%29%7B100000%7D%29b%20%3D%3E%20x";
    for path in [
        format!("/api/v1/media/recognize?title=Fight.Club.1999&custom_words={encoded}"),
        format!(
            "/api/v1/media/recognize-path?path=/downloads/Fight.Club.1999.mkv&custom_words={encoded}"
        ),
    ] {
        let started = Instant::now();
        let response = app
            .request(Method::GET, &path, Auth::Bearer(&admin.access_token), None)
            .await;
        let elapsed = started.elapsed();
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "path {path}: {}",
            response.text()
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "exploding rule rejection took too long for {path}: {elapsed:?}"
        );
    }
}

#[tokio::test]
async fn site_mutations_evict_cached_http_control_state() {
    let app = TestApp::new("p0-site-evict").await;
    let (admin, _) = app.bootstrap_admin("p0-site-evict").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Mock Evict",
                "domain": "mock-evict.example",
                "url": "https://mock-evict.example/",
                "note": {"schema": "json", "search_path": "/api/torrents?search={keyword}&page={page}"}
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let site_id = created.json()["id"].as_i64().expect("site id");
    let controls = app.state.http.controls();

    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    assert_eq!(controls.len(), 1);
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"priority": 7})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    assert_eq!(controls.len(), 0, "PATCH must evict site control state");

    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    let cookie = app
        .request(
            Method::PUT,
            &format!("/api/v1/sites/{site_id}/cookie"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "sid=abc"})),
        )
        .await;
    assert_eq!(cookie.status, StatusCode::NO_CONTENT, "{}", cookie.text());
    assert_eq!(
        controls.len(),
        0,
        "set_cookie must evict site control state"
    );

    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    let priorities = app
        .request(
            Method::PUT,
            "/api/v1/sites/priorities",
            Auth::Bearer(&admin.access_token),
            Some(&json!([{"id": site_id, "priority": 3}])),
        )
        .await;
    assert_eq!(
        priorities.status,
        StatusCode::NO_CONTENT,
        "{}",
        priorities.text()
    );
    assert_eq!(
        controls.len(),
        0,
        "priorities must evict site control state"
    );

    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert_eq!(controls.len(), 0, "DELETE must evict site control state");
}

#[tokio::test]
async fn logout_with_invalid_bearer_still_revokes_valid_cookie() {
    let app = TestApp::new("p0-logout-fallback").await;
    let (admin, _) = app.bootstrap_admin("p0-logout-fallback").await;
    assert_eq!(
        resource_cookie_status(&app, Auth::Cookie(&admin.cookie)).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "valid resource cookie must pass ResourceCookieAuth before logout"
    );
    let mut request = app.build_request(
        Method::POST,
        "/api/v1/auth/logout",
        Auth::Cookie(&admin.cookie),
        None,
    );
    request.headers_mut().insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_static("Bearer not-a-valid-jwt"),
    );
    let response = app
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        resource_cookie_status(&app, Auth::Cookie(&admin.cookie)).await,
        StatusCode::UNAUTHORIZED,
        "logout must revoke the resource cookie via token_version"
    );
    assert_eq!(
        me_status(&app, Auth::Bearer(&admin.access_token)).await,
        StatusCode::UNAUTHORIZED
    );
}

async fn open_login_request(addr: SocketAddr, username: String, password: &str) -> TcpStream {
    let body = serde_json::to_vec(&json!({
        "username": username,
        "password": password
    }))
    .expect("login body serializes");
    let mut request = format!(
        "POST /api/v1/auth/login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    let mut stream = TcpStream::connect(addr).await.expect("tcp connect");
    stream
        .write_all(&request)
        .await
        .expect("write login request");
    stream.flush().await.expect("flush login request");
    stream
}

async fn read_login_status(mut stream: TcpStream) -> StatusCode {
    let mut response = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut chunk))
            .await
            .expect("login response arrives before timeout")
            .expect("login response readable");
        if read == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
        if response.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&response);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("response starts with HTTP status line");
    StatusCode::from_u16(status).expect("valid status code")
}

#[tokio::test]
async fn closed_login_connections_release_argon2_waiters_and_do_not_lock_out_new_logins() {
    let app = TestApp::new("p0-argon2-disconnect").await;
    let _ = app.bootstrap_admin("p0-argon2-disconnect").await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("tcp listener binds");
    let addr = listener.local_addr().expect("listener local addr");
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.app
                .clone()
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });

    // 18 个并发登录：2 个拿到 Argon2 permit，16 个进入有界等待队列；随后强制断开连接。
    let mut pending = Vec::new();
    for index in 0..18 {
        pending.push(open_login_request(
            addr,
            format!("flood-{index}"),
            "FloodPass123!",
        ));
    }
    let streams = join_all(pending).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    drop(streams);
    // 等待首批 2 个 Argon2 校验结束、permit 释放，同时让被取消的等待任务完成 drop。
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 再占满 2 个 Argon2 permit，使后续合法登录必须进入等待队列；若等待计数泄漏，
    // 它会立即命中“服务器繁忙”429，而不是在 permit 释放后成功。
    let mut holders = Vec::new();
    for index in 0..2 {
        holders.push(open_login_request(
            addr,
            format!("holder-{index}"),
            "FloodPass123!",
        ));
    }
    let holder_streams = join_all(holders).await;
    tokio::time::sleep(Duration::from_millis(10)).await;

    let stream = open_login_request(addr, "admin".to_owned(), "AdminPass123!").await;
    let status = read_login_status(stream).await;
    drop(holder_streams);
    assert_eq!(
        status,
        StatusCode::OK,
        "legal login must succeed after cancelled waiters released their slots"
    );
    server.abort();
}
