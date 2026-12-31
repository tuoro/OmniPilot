//! M1/L2 集成测试：可信代理来源解析、资源 Cookie Secure 边界与认证头 fail-closed。

mod common;

use std::net::SocketAddr;

use axum::http::header::{AUTHORIZATION, SET_COOKIE};
use axum::http::{HeaderValue, Method, StatusCode};
use common::{Auth, HttpResponse, TestApp};
use omni_core::TrustedProxies;
use serde_json::json;

const ADMIN_PASSWORD: &str = "AdminPass123!";

fn sock(ip: &str) -> SocketAddr {
    SocketAddr::new(ip.parse().expect("test ip"), 40_000)
}

fn append_headers(
    mut request: axum::http::Request<axum::body::Body>,
    headers: &[(&'static str, &str)],
) -> axum::http::Request<axum::body::Body> {
    for (name, value) in headers {
        request
            .headers_mut()
            .append(*name, HeaderValue::from_str(value).expect("header value"));
    }
    request
}

fn append_raw_headers(
    mut request: axum::http::Request<axum::body::Body>,
    headers: &[(&'static str, &[u8])],
) -> axum::http::Request<axum::body::Body> {
    for (name, value) in headers {
        request
            .headers_mut()
            .append(*name, HeaderValue::from_bytes(value).expect("raw header"));
    }
    request
}

enum BadApiKey<'a> {
    Duplicate(&'a str),
    NonUtf8,
    Wrong,
}

fn add_bad_api_key(headers: &mut axum::http::HeaderMap, case: &BadApiKey<'_>) {
    match case {
        BadApiKey::Duplicate(valid) => {
            headers.append("x-api-key", HeaderValue::from_str(valid).expect("header"));
            headers.append("x-api-key", HeaderValue::from_static("wrong-key"));
        }
        BadApiKey::NonUtf8 => {
            headers.insert(
                "x-api-key",
                HeaderValue::from_bytes(&[0xff, 0xfe]).expect("opaque header"),
            );
        }
        BadApiKey::Wrong => {
            headers.insert("x-api-key", HeaderValue::from_static("wrong-key"));
        }
    }
}

fn set_cookie_values(response: &HttpResponse) -> Vec<String> {
    response
        .headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect()
}

async fn login_from(
    app: &TestApp,
    addr: SocketAddr,
    headers: &[(&'static str, &str)],
    username: &str,
    password: &str,
) -> HttpResponse {
    let request = app.build_request_from_addr(
        addr,
        Method::POST,
        "/api/v1/auth/login",
        Auth::None,
        Some(&json!({"username": username, "password": password})),
    );
    app.execute(append_headers(request, headers)).await
}

async fn login_with_raw_headers(
    app: &TestApp,
    addr: SocketAddr,
    headers: &[(&'static str, &[u8])],
    username: &str,
    password: &str,
) -> HttpResponse {
    let request = app.build_request_from_addr(
        addr,
        Method::POST,
        "/api/v1/auth/login",
        Auth::None,
        Some(&json!({"username": username, "password": password})),
    );
    app.execute(append_raw_headers(request, headers)).await
}

fn session_from_login(response: &HttpResponse) -> (String, String) {
    assert_eq!(
        response.status,
        StatusCode::OK,
        "login failed: {}",
        response.text()
    );
    let token = response.json()["access_token"]
        .as_str()
        .expect("access token")
        .to_owned();
    let cookie = set_cookie_values(response)
        .into_iter()
        .find_map(|cookie| {
            cookie
                .strip_prefix("omnipilot_resource=")
                .and_then(|rest| rest.split(';').next())
                .map(str::to_owned)
        })
        .expect("login sets resource cookie");
    (token, cookie)
}

async fn refresh_secure(
    app: &TestApp,
    bearer: &str,
    peer: SocketAddr,
    headers: &[(&'static str, &str)],
) -> bool {
    let request = app.build_request_from_addr(
        peer,
        Method::GET,
        "/api/v1/users/me",
        Auth::Bearer(bearer),
        None,
    );
    let response = app.execute(append_headers(request, headers)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    set_cookie_values(&response)
        .into_iter()
        .find(|cookie| cookie.contains("omnipilot_resource="))
        .map(|cookie| cookie.to_ascii_lowercase().contains("; secure"))
        .expect("Bearer API response refreshes resource cookie")
}

async fn mcp_from(
    app: &TestApp,
    addr: SocketAddr,
    headers: &[(&'static str, &str)],
) -> HttpResponse {
    let request = app.build_request_from_addr(
        addr,
        Method::POST,
        "/api/v1/mcp",
        Auth::None,
        Some(&json!({})),
    );
    app.execute(append_headers(request, headers)).await
}

#[tokio::test]
async fn untrusted_peer_ignores_forwarded_headers_for_throttle_and_cookie() {
    let app = TestApp::new("proxy-untrusted").await;
    let _ = app.bootstrap_admin("proxy-untrusted").await;
    let attacker = sock("203.0.113.10");
    let spoof = [
        ("x-forwarded-for", "198.51.100.7"),
        ("x-forwarded-proto", "https"),
    ];
    let login = login_from(&app, attacker, &spoof, "admin", ADMIN_PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let resource = set_cookie_values(&login)
        .into_iter()
        .find(|cookie| cookie.contains("omnipilot_resource="))
        .expect("resource cookie");
    assert!(
        !resource.to_ascii_lowercase().contains("; secure"),
        "untrusted XFP must not mark cookie secure: {resource}"
    );

    for _ in 0..5 {
        let response =
            login_from(&app, attacker, &spoof, "spoofed-user", "wrong-password-123").await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    let locked = login_from(&app, attacker, &[], "spoofed-user", "wrong-password-123").await;
    assert_eq!(
        locked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "throttle bucket must be the untrusted peer IP, not spoofed XFF"
    );

    // 被伪造的“客户端 IP”桶不应被污染。
    let spoofed_peer = sock("198.51.100.7");
    let ok = login_from(&app, spoofed_peer, &[], "admin", ADMIN_PASSWORD).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text());
}

#[tokio::test]
async fn trusted_proxy_chain_resolves_client_ip_and_secure_cookie() {
    let trusted = TrustedProxies::parse("10.0.0.0/8, ::ffff:127.0.0.1").expect("trusted");
    let app = TestApp::new_with_trusted_proxies("proxy-trusted", trusted).await;
    let _ = app.bootstrap_admin("proxy-trusted").await;
    let nginx = sock("10.0.0.2");
    let chain = [
        ("x-forwarded-for", "198.51.100.7, 10.0.0.1"),
        ("x-forwarded-proto", "https, http"),
    ];
    let login = login_from(&app, nginx, &chain, "admin", ADMIN_PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    assert!(
        set_cookie_values(&login)
            .iter()
            .any(|cookie| cookie.contains("omnipilot_resource=")
                && cookie.to_ascii_lowercase().contains("; secure")),
        "trusted XFP https must mark resource cookie secure"
    );

    let proxy_a = sock("10.0.0.3");
    let proxy_b = sock("10.0.0.4");
    for _ in 0..5 {
        let response = login_from(&app, proxy_a, &chain, "chain-user", "wrong-password-123").await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    let locked = login_from(&app, proxy_b, &chain, "chain-user", "wrong-password-123").await;
    assert_eq!(
        locked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "same resolved client IP must share the login bucket across trusted proxies"
    );
    let other_chain = [
        ("x-forwarded-for", "198.51.100.8, 10.0.0.1"),
        ("x-forwarded-proto", "https"),
    ];
    let other = login_from(&app, proxy_a, &other_chain, "admin", ADMIN_PASSWORD).await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.text());

    // 多 XFF header：逆序遍历 header 与 token。
    let multi = [
        ("x-forwarded-for", "198.51.100.9"),
        ("x-forwarded-for", "10.0.0.1"),
        ("x-forwarded-proto", "https"),
    ];
    for _ in 0..5 {
        let response = login_from(&app, nginx, &multi, "multi-user", "wrong-password-123").await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    let multi_locked = login_from(&app, nginx, &multi, "multi-user", "wrong-password-123").await;
    assert_eq!(multi_locked.status, StatusCode::TOO_MANY_REQUESTS);
    let multi_other = [
        ("x-forwarded-for", "198.51.100.10"),
        ("x-forwarded-for", "10.0.0.1"),
        ("x-forwarded-proto", "https"),
    ];
    let other = login_from(&app, nginx, &multi_other, "admin", ADMIN_PASSWORD).await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.text());

    // 畸形 token 立即停止并回退到最后一个合法可信跳（直连 peer）。
    let malformed = [
        ("x-forwarded-for", "203.0.113.9, unknown"),
        ("x-forwarded-proto", "https"),
    ];
    for _ in 0..5 {
        let response = login_from(
            &app,
            nginx,
            &malformed,
            "malformed-user",
            "wrong-password-123",
        )
        .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    let fallback_locked =
        login_from(&app, nginx, &[], "malformed-user", "wrong-password-123").await;
    assert_eq!(
        fallback_locked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "malformed token must fall back to the trusted peer bucket"
    );
    let valid_client = login_from(
        &app,
        nginx,
        &[("x-forwarded-for", "203.0.113.9")],
        "admin",
        ADMIN_PASSWORD,
    )
    .await;
    assert_eq!(
        valid_client.status,
        StatusCode::OK,
        "{}",
        valid_client.text()
    );

    // 任一 XFP token 非法即 fail-closed，不设置 Secure。
    let invalid_proto = [
        ("x-forwarded-for", "198.51.100.20"),
        ("x-forwarded-proto", "https, bogus"),
    ];
    let invalid_proto_login =
        login_from(&app, nginx, &invalid_proto, "admin", ADMIN_PASSWORD).await;
    assert_eq!(
        invalid_proto_login.status,
        StatusCode::OK,
        "{}",
        invalid_proto_login.text()
    );
    let invalid_cookie = set_cookie_values(&invalid_proto_login)
        .into_iter()
        .find(|cookie| cookie.contains("omnipilot_resource="))
        .expect("resource cookie");
    assert!(
        !invalid_cookie.to_ascii_lowercase().contains("; secure"),
        "invalid XFP token must fail closed: {invalid_cookie}"
    );

    // IPv4-mapped IPv6 双栈：peer 与 hop 均归一化，桶与信任匹配一致。
    let mapped_peer = sock("::ffff:127.0.0.1");
    let mapped_headers = [
        ("x-forwarded-for", "203.0.113.77"),
        ("x-forwarded-proto", "https"),
    ];
    let mapped_login =
        login_from(&app, mapped_peer, &mapped_headers, "admin", ADMIN_PASSWORD).await;
    assert_eq!(
        mapped_login.status,
        StatusCode::OK,
        "{}",
        mapped_login.text()
    );
    assert!(
        set_cookie_values(&mapped_login)
            .iter()
            .any(|cookie| cookie.contains("omnipilot_resource=")
                && cookie.to_ascii_lowercase().contains("; secure"))
    );
    for _ in 0..5 {
        let response = login_from(
            &app,
            mapped_peer,
            &mapped_headers,
            "mapped-user",
            "wrong-password-123",
        )
        .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    let v4_peer = sock("127.0.0.1");
    let mapped_locked = login_from(
        &app,
        v4_peer,
        &mapped_headers,
        "mapped-user",
        "wrong-password-123",
    )
    .await;
    assert_eq!(
        mapped_locked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "IPv4-mapped IPv6 and IPv4 peers must share the same client bucket"
    );
}

#[tokio::test]
async fn non_utf8_left_xff_does_not_poison_trusted_client_or_proxy_bucket() {
    let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
    let app = TestApp::new_with_trusted_proxies("proxy-non-utf8-xff", trusted).await;
    let _ = app.bootstrap_admin("proxy-non-utf8-xff").await;
    let nginx = sock("10.0.0.2");
    let other_proxy = sock("10.0.0.3");
    let dirty: &[u8] = &[0xff, 0xfe];
    let dirty_plus_client: [(&'static str, &[u8]); 2] = [
        ("x-forwarded-for", dirty),
        ("x-forwarded-for", b"203.0.113.7"),
    ];
    for _ in 0..5 {
        let response = login_with_raw_headers(
            &app,
            nginx,
            &dirty_plus_client,
            "xff-user",
            "wrong-password-123",
        )
        .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }

    // 解析出的客户端 IP 是右侧可信代理追加的 203.0.113.7：换一个可信代理
    // 携带干净 XFF 也应命中同一登录桶。
    let locked = login_from(
        &app,
        other_proxy,
        &[("x-forwarded-for", "203.0.113.7")],
        "xff-user",
        "wrong-password-123",
    )
    .await;
    assert_eq!(
        locked.status,
        StatusCode::TOO_MANY_REQUESTS,
        "rightmost trusted XFF hop must resolve to the client bucket"
    );

    // 代理自身 peer 桶未被污染：同一用户名不带 XFF 仍可正常尝试。
    let proxy_peer = login_from(&app, nginx, &[], "xff-user", "wrong-password-123").await;
    assert_eq!(
        proxy_peer.status,
        StatusCode::UNAUTHORIZED,
        "trusted proxy peer bucket must not be poisoned by left dirty XFF"
    );

    // 不同客户端 IP 不受影响。
    let other_client = login_from(
        &app,
        nginx,
        &[("x-forwarded-for", "203.0.113.8")],
        "admin",
        ADMIN_PASSWORD,
    )
    .await;
    assert_eq!(
        other_client.status,
        StatusCode::OK,
        "{}",
        other_client.text()
    );
}

#[tokio::test]
async fn logout_and_refresh_secure_attribute_and_duplicate_headers_fail_closed() {
    let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
    let app = TestApp::new_with_trusted_proxies("proxy-cookie", trusted).await;
    let _ = app.bootstrap_admin("proxy-cookie").await;
    let trusted_peer = sock("10.0.0.2");
    let untrusted_peer = sock("203.0.113.10");
    let xfp_https = [("x-forwarded-proto", "https")];

    let trusted_login = login_from(&app, trusted_peer, &xfp_https, "admin", ADMIN_PASSWORD).await;
    let (access_token, resource_cookie) = session_from_login(&trusted_login);

    // 可信代理 + XFP https：Bearer 刷新资源 Cookie 必须带 Secure。
    let refresh = app
        .execute(append_headers(
            app.build_request_from_addr(
                trusted_peer,
                Method::GET,
                "/api/v1/users/me",
                Auth::Bearer(&access_token),
                None,
            ),
            &xfp_https,
        ))
        .await;
    assert_eq!(refresh.status, StatusCode::OK, "{}", refresh.text());
    assert!(
        set_cookie_values(&refresh).iter().any(|cookie| {
            cookie.contains("omnipilot_resource=")
                && cookie.to_ascii_lowercase().contains("; secure")
        }),
        "trusted refresh must set Secure cookie"
    );

    // 不可信直连伪造 XFP https：刷新不得带 Secure。
    let untrusted_refresh = app
        .execute(append_headers(
            app.build_request_from_addr(
                untrusted_peer,
                Method::GET,
                "/api/v1/users/me",
                Auth::Bearer(&access_token),
                None,
            ),
            &xfp_https,
        ))
        .await;
    assert_eq!(untrusted_refresh.status, StatusCode::OK);
    let untrusted_cookie = set_cookie_values(&untrusted_refresh)
        .into_iter()
        .find(|cookie| cookie.contains("omnipilot_resource="))
        .expect("untrusted refresh sets cookie");
    assert!(
        !untrusted_cookie.to_ascii_lowercase().contains("; secure"),
        "untrusted XFP must not set Secure: {untrusted_cookie}"
    );

    // 重复 Authorization：refresh 不刷新（无 Set-Cookie），认证返回 401。
    let mut duplicate_refresh = app.build_request_from_addr(
        trusted_peer,
        Method::GET,
        "/api/v1/users/me",
        Auth::Bearer(&access_token),
        None,
    );
    duplicate_refresh
        .headers_mut()
        .append(AUTHORIZATION, HeaderValue::from_static("Bearer invalid"));
    let duplicate_refresh = app.execute(duplicate_refresh).await;
    assert_eq!(duplicate_refresh.status, StatusCode::UNAUTHORIZED);
    assert!(
        set_cookie_values(&duplicate_refresh).is_empty(),
        "duplicate Authorization must not refresh resource cookie"
    );

    // 可信 logout：清除 Cookie 带 Secure。
    let logout_trusted = app
        .execute(append_headers(
            app.build_request_from_addr(
                trusted_peer,
                Method::POST,
                "/api/v1/auth/logout",
                Auth::Cookie(&resource_cookie),
                None,
            ),
            &xfp_https,
        ))
        .await;
    assert_eq!(logout_trusted.status, StatusCode::NO_CONTENT);
    let cleared = set_cookie_values(&logout_trusted).join("\n");
    assert!(
        cleared.contains("omnipilot_resource=")
            && cleared.to_ascii_lowercase().contains("; secure"),
        "trusted logout must clear cookie with Secure: {cleared}"
    );

    // 不可信 logout：即使伪造 XFP https，清除 Cookie 也不带 Secure。
    let untrusted_login =
        login_from(&app, untrusted_peer, &xfp_https, "admin", ADMIN_PASSWORD).await;
    let (_, untrusted_resource) = session_from_login(&untrusted_login);
    let logout_untrusted = app
        .execute(append_headers(
            app.build_request_from_addr(
                untrusted_peer,
                Method::POST,
                "/api/v1/auth/logout",
                Auth::Cookie(&untrusted_resource),
                None,
            ),
            &xfp_https,
        ))
        .await;
    assert_eq!(logout_untrusted.status, StatusCode::NO_CONTENT);
    let cleared = set_cookie_values(&logout_untrusted).join("\n");
    assert!(cleared.contains("omnipilot_resource="));
    assert!(
        !cleared.to_ascii_lowercase().contains("; secure"),
        "untrusted logout must not set Secure: {cleared}"
    );

    // 重复 Authorization 的 logout 不撤销有效令牌。
    let fresh_login = login_from(&app, trusted_peer, &xfp_https, "admin", ADMIN_PASSWORD).await;
    let (fresh_token, _) = session_from_login(&fresh_login);
    let mut duplicate_logout = app.build_request_from_addr(
        trusted_peer,
        Method::POST,
        "/api/v1/auth/logout",
        Auth::Bearer(&fresh_token),
        None,
    );
    duplicate_logout
        .headers_mut()
        .append(AUTHORIZATION, HeaderValue::from_static("Bearer invalid"));
    let duplicate_logout = app.execute(duplicate_logout).await;
    assert_eq!(duplicate_logout.status, StatusCode::NO_CONTENT);
    let still_valid = app
        .execute(append_headers(
            app.build_request_from_addr(
                trusted_peer,
                Method::GET,
                "/api/v1/users/me",
                Auth::Bearer(&fresh_token),
                None,
            ),
            &xfp_https,
        ))
        .await;
    assert_eq!(
        still_valid.status,
        StatusCode::OK,
        "duplicate Authorization logout must not revoke token: {}",
        still_valid.text()
    );
}

#[tokio::test]
async fn duplicate_auth_headers_fail_closed_without_cookie_fallback() {
    let app = TestApp::new("auth-duplicate").await;
    let (admin, api_key) = app.bootstrap_admin("auth-duplicate").await;
    let valid_bearer = format!("Bearer {}", admin.access_token);

    for order in [
        [valid_bearer.as_str(), "Bearer invalid"],
        ["Bearer invalid", valid_bearer.as_str()],
    ] {
        let mut request = app.build_request(Method::GET, "/api/v1/users/me", Auth::None, None);
        for value in order {
            request
                .headers_mut()
                .append(AUTHORIZATION, HeaderValue::from_str(value).expect("header"));
        }
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "duplicate Authorization {order:?} must be 401"
        );
    }

    for values in [
        [api_key.as_str(), "wrong-key"],
        ["wrong-key", api_key.as_str()],
        [api_key.as_str(), api_key.as_str()],
    ] {
        let mut request = app.build_request(Method::GET, "/api/v1/users/me", Auth::None, None);
        for value in values {
            request
                .headers_mut()
                .append("x-api-key", HeaderValue::from_str(value).expect("header"));
        }
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "duplicate X-API-Key {values:?} must be 401"
        );
    }

    let single_bearer = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(single_bearer.status, StatusCode::OK);
    let single_api_key = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::ApiKey(&api_key),
            None,
        )
        .await;
    assert_eq!(single_api_key.status, StatusCode::OK);

    // 重复 Authorization 不得降级回退到有效 Cookie。
    let mut cookie_with_duplicate_auth = app.build_request(
        Method::GET,
        "/api/v1/users/me",
        Auth::Cookie(&admin.cookie),
        None,
    );
    cookie_with_duplicate_auth
        .headers_mut()
        .append(AUTHORIZATION, HeaderValue::from_static("Bearer invalid"));
    cookie_with_duplicate_auth
        .headers_mut()
        .append(AUTHORIZATION, HeaderValue::from_static("Bearer invalid-2"));
    let response = app.execute(cookie_with_duplicate_auth).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "duplicate Authorization must not fall back to cookie"
    );

    // 重复 X-API-Key 不得降级回退到有效 Cookie。
    let mut cookie_with_duplicate_key = app.build_request(
        Method::GET,
        "/api/v1/users/me",
        Auth::Cookie(&admin.cookie),
        None,
    );
    cookie_with_duplicate_key.headers_mut().append(
        "x-api-key",
        HeaderValue::from_str(&api_key).expect("header"),
    );
    cookie_with_duplicate_key
        .headers_mut()
        .append("x-api-key", HeaderValue::from_static("wrong-key"));
    let response = app.execute(cookie_with_duplicate_key).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "duplicate X-API-Key must not fall back to cookie"
    );

    // 重复 X-API-Key 的 logout 不撤销有效 Cookie 对应的用户令牌。
    let mut logout_with_duplicate_key = app.build_request(
        Method::POST,
        "/api/v1/auth/logout",
        Auth::Cookie(&admin.cookie),
        None,
    );
    logout_with_duplicate_key.headers_mut().append(
        "x-api-key",
        HeaderValue::from_str(&api_key).expect("header"),
    );
    logout_with_duplicate_key
        .headers_mut()
        .append("x-api-key", HeaderValue::from_static("wrong-key"));
    let response = app.execute(logout_with_duplicate_key).await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let still_valid = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        still_valid.status,
        StatusCode::OK,
        "duplicate X-API-Key logout must not revoke token: {}",
        still_valid.text()
    );
}

#[tokio::test]
async fn combined_bearer_and_invalid_api_key_fail_closed_across_me_logout_and_refresh() {
    let app = TestApp::new("auth-combined").await;
    let (admin, api_key) = app.bootstrap_admin("auth-combined").await;
    let cases = [
        ("duplicate", BadApiKey::Duplicate(api_key.as_str())),
        ("non_utf8", BadApiKey::NonUtf8),
        ("wrong", BadApiKey::Wrong),
    ];

    for (label, case) in &cases {
        // GET /users/me：401 且 refresh_resource_cookie 不得刷新资源 Cookie。
        let mut me = app.build_request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&admin.access_token),
            None,
        );
        add_bad_api_key(me.headers_mut(), case);
        let response = app.execute(me).await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "{label}: /users/me"
        );
        assert!(
            set_cookie_values(&response).is_empty(),
            "{label}: invalid combined credentials must not refresh resource cookie"
        );

        // POST /auth/logout：仍 204 清理 Cookie，但不得撤销有效 Bearer 会话。
        let mut logout = app.build_request(
            Method::POST,
            "/api/v1/auth/logout",
            Auth::Bearer(&admin.access_token),
            None,
        );
        add_bad_api_key(logout.headers_mut(), case);
        let response = app.execute(logout).await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{label}: logout");
        let still_valid = app
            .request(
                Method::GET,
                "/api/v1/users/me",
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        assert_eq!(
            still_valid.status,
            StatusCode::OK,
            "{label}: invalid X-API-Key logout must not revoke token: {}",
            still_valid.text()
        );
        assert!(
            set_cookie_values(&still_valid)
                .iter()
                .any(|cookie| cookie.contains("omnipilot_resource=")),
            "{label}: valid Bearer after rejected logout should still refresh resource cookie"
        );
    }

    // 双凭据均有效：Bearer 用户优先，且资源 Cookie 正常刷新。
    let mut both_valid = app.build_request(
        Method::GET,
        "/api/v1/users/me",
        Auth::Bearer(&admin.access_token),
        None,
    );
    both_valid.headers_mut().insert(
        "x-api-key",
        HeaderValue::from_str(&api_key).expect("header"),
    );
    let response = app.execute(both_valid).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert!(
        set_cookie_values(&response)
            .iter()
            .any(|cookie| cookie.contains("omnipilot_resource=")),
        "both valid credentials should refresh resource cookie"
    );
}

#[tokio::test]
async fn single_invalid_api_key_does_not_fall_back_to_cookie_on_logout() {
    let app = TestApp::new("auth-single-key").await;
    let (admin, _) = app.bootstrap_admin("auth-single-key").await;
    let mut logout = app.build_request(
        Method::POST,
        "/api/v1/auth/logout",
        Auth::Cookie(&admin.cookie),
        None,
    );
    logout
        .headers_mut()
        .insert("x-api-key", HeaderValue::from_static("wrong-key"));
    let response = app.execute(logout).await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let bearer_me = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        bearer_me.status,
        StatusCode::OK,
        "single invalid X-API-Key logout must not revoke bearer session: {}",
        bearer_me.text()
    );
    let cookie_me = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(
        cookie_me.status,
        StatusCode::UNAUTHORIZED,
        "resource cookie must not authenticate AuthUser endpoints: {}",
        cookie_me.text()
    );
}

#[tokio::test]
async fn logout_without_connect_info_clears_cookie_and_revokes_token() {
    let app = TestApp::new("logout-no-connect-info").await;
    let (admin, _) = app.bootstrap_admin("logout-no-connect-info").await;
    let mut request = app.build_request(
        Method::POST,
        "/api/v1/auth/logout",
        Auth::Bearer(&admin.access_token),
        None,
    );
    assert!(
        request
            .extensions_mut()
            .remove::<axum::extract::ConnectInfo<SocketAddr>>()
            .is_some(),
        "test request must not carry ConnectInfo"
    );
    let response = app.execute(request).await;
    assert_eq!(
        response.status,
        StatusCode::NO_CONTENT,
        "{}",
        response.text()
    );
    let cleared = set_cookie_values(&response).join("\n");
    assert!(
        cleared.contains("omnipilot_resource=")
            && !cleared.to_ascii_lowercase().contains("; secure"),
        "logout without ConnectInfo must clear cookie without Secure: {cleared}"
    );
    let me = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        me.status,
        StatusCode::UNAUTHORIZED,
        "logout without ConnectInfo must still revoke token"
    );
}

#[tokio::test]
async fn resource_cookie_never_authenticates_auth_user_or_superuser_endpoints() {
    let app = TestApp::new("resource-cookie-scope").await;
    let (admin, _) = app.bootstrap_admin("resource-cookie-scope").await;

    for (method, path, body) in [
        (Method::GET, "/api/v1/users/me", None),
        (Method::POST, "/api/v1/subsonic/credentials", None),
        (Method::POST, "/api/v1/library/roots", Some(json!({}))),
    ] {
        let response = app
            .request(method, path, Auth::Cookie(&admin.cookie), body.as_ref())
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "resource cookie must be rejected on {path}: {}",
            response.text()
        );
    }

    // 显式 Bearer 认证不受影响。
    let bearer = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(bearer.status, StatusCode::OK, "{}", bearer.text());
}

#[tokio::test]
async fn resource_cookie_fetch_site_restrictions_for_cover_and_sse() {
    let app = TestApp::new("resource-cookie-fetch-site").await;
    let (admin, _) = app.bootstrap_admin("resource-cookie-fetch-site").await;

    // ResourceCookieAuth（SSE）：认证先于 query 校验，因此用非法分页参数区分
    // “认证通过（422）”与“被拒绝（403）”。
    let sse_path = "/api/v1/search/title/stream?keyword=Fight&page_size=1";
    for value in [None, Some("same-origin"), Some("none")] {
        let mut request =
            app.build_request(Method::GET, sse_path, Auth::Cookie(&admin.cookie), None);
        if let Some(value) = value {
            request.headers_mut().insert(
                "sec-fetch-site",
                HeaderValue::from_str(value).expect("sec-fetch-site header"),
            );
        }
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "allowed SSE Sec-Fetch-Site {value:?}: {}",
            response.text()
        );
    }
    for value in ["cross-site", "same-site", "weird", "CROSS-SITE"] {
        let mut request =
            app.build_request(Method::GET, sse_path, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "sec-fetch-site",
            HeaderValue::from_str(value).expect("sec-fetch-site header"),
        );
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::FORBIDDEN,
            "forbidden SSE Sec-Fetch-Site {value:?}: {}",
            response.text()
        );
    }

    // 重复 Sec-Fetch-Site 必须 fail-closed。
    let mut duplicate = app.build_request(Method::GET, sse_path, Auth::Cookie(&admin.cookie), None);
    duplicate
        .headers_mut()
        .append("sec-fetch-site", HeaderValue::from_static("same-origin"));
    duplicate
        .headers_mut()
        .append("sec-fetch-site", HeaderValue::from_static("none"));
    assert_eq!(
        app.execute(duplicate).await.status,
        StatusCode::FORBIDDEN,
        "duplicate Sec-Fetch-Site must be rejected"
    );

    // ResourceAuth（封面）：认证通过后缺失文件返回 404；跨站 / 同站先被 403。
    let cover_path = "/api/v1/music/cover?path=missing-cover.wav";
    for value in [None, Some("same-origin"), Some("none")] {
        let mut request =
            app.build_request(Method::GET, cover_path, Auth::Cookie(&admin.cookie), None);
        if let Some(value) = value {
            request.headers_mut().insert(
                "sec-fetch-site",
                HeaderValue::from_str(value).expect("sec-fetch-site header"),
            );
        }
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::NOT_FOUND,
            "allowed cover Sec-Fetch-Site {value:?}: {}",
            response.text()
        );
    }
    for value in ["cross-site", "same-site"] {
        let mut request =
            app.build_request(Method::GET, cover_path, Auth::Cookie(&admin.cookie), None);
        request.headers_mut().insert(
            "sec-fetch-site",
            HeaderValue::from_str(value).expect("sec-fetch-site header"),
        );
        let response = app.execute(request).await;
        assert_eq!(
            response.status,
            StatusCode::FORBIDDEN,
            "forbidden cover Sec-Fetch-Site {value:?}: {}",
            response.text()
        );
    }
}

#[tokio::test]
async fn xfp_uses_trusted_hop_depth_for_secure_cookie() {
    let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
    let app = TestApp::new_with_trusted_proxies("xfp-hop-depth", trusted).await;
    let _ = app.bootstrap_admin("xfp-hop-depth").await;
    let proxy = sock("10.0.0.2");
    let login = login_from(
        &app,
        proxy,
        &[
            ("x-forwarded-for", "198.51.100.7"),
            ("x-forwarded-proto", "https"),
        ],
        "admin",
        ADMIN_PASSWORD,
    )
    .await;
    let (access_token, _) = session_from_login(&login);

    let one_hop = |xfp: &'static str| {
        [
            ("x-forwarded-for", "198.51.100.7"),
            ("x-forwarded-proto", xfp),
        ]
    };
    let two_hops = |xfp: &'static str| {
        [
            ("x-forwarded-for", "198.51.100.7, 10.0.0.1"),
            ("x-forwarded-proto", xfp),
        ]
    };

    // 1) 单个可信代理 + 单个 https token。
    assert!(refresh_secure(&app, &access_token, proxy, &one_hop("https")).await);
    // 2) 客户端伪造左端 https：1 个可信跳只能取到右端 http。
    assert!(!refresh_secure(&app, &access_token, proxy, &one_hop("https, http")).await);
    // 3) 客户端伪造左端 http 不能把 https 降级。
    assert!(refresh_secure(&app, &access_token, proxy, &one_hop("http, https")).await);
    // 4) CDN(https) -> Nginx(http) -> OmniPilot：两个可信跳取左端 https。
    assert!(refresh_secure(&app, &access_token, proxy, &two_hops("https, http")).await);
    // 5) 两个可信跳下客户端伪造 http 不能降级。
    assert!(refresh_secure(&app, &access_token, proxy, &two_hops("http, https, http")).await);
    // 6) 两个可信跳下客户端伪造 https 被右端 http 击败。
    assert!(!refresh_secure(&app, &access_token, proxy, &two_hops("https, http, http")).await);
    // 7) 不可信 peer 完全忽略 XFP。
    assert!(
        !refresh_secure(
            &app,
            &access_token,
            sock("203.0.113.10"),
            &[("x-forwarded-proto", "https")],
        )
        .await
    );
}

#[tokio::test]
async fn mcp_rate_limit_uses_resolved_client_ip_and_shares_bucket_across_proxies() {
    let trusted = TrustedProxies::parse("10.0.0.0/8").expect("trusted");
    let app = TestApp::new_with_trusted_proxies("mcp-proxy", trusted).await;
    let _ = app.bootstrap_admin("mcp-proxy").await;
    let peer_a = sock("10.0.0.2");
    let peer_b = sock("10.0.0.3");
    let client_a = [("x-forwarded-for", "203.0.113.50")];

    let mut limited = false;
    for _ in 0..200 {
        let response = mcp_from(&app, peer_a, &client_a).await;
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
    }
    assert!(limited, "expected MCP rate limit to trigger");
    let shared = mcp_from(&app, peer_b, &client_a).await;
    assert_eq!(
        shared.status,
        StatusCode::TOO_MANY_REQUESTS,
        "same resolved client IP must share MCP bucket across trusted proxies"
    );
    let other = mcp_from(&app, peer_a, &[("x-forwarded-for", "203.0.113.51")]).await;
    assert_ne!(
        other.status,
        StatusCode::TOO_MANY_REQUESTS,
        "different resolved client IP must have an independent MCP bucket"
    );

    // 登录与 MCP 使用独立限流桶：MCP 桶耗尽后登录仍可成功。
    let login = login_from(&app, peer_a, &client_a, "admin", ADMIN_PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());

    // 登录桶锁定也不影响同客户端的 MCP 桶。
    let login_client = [("x-forwarded-for", "203.0.113.52")];
    for _ in 0..5 {
        let response = login_from(
            &app,
            peer_a,
            &login_client,
            "mcp-login-user",
            "wrong-password-123",
        )
        .await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    }
    let locked = login_from(
        &app,
        peer_a,
        &login_client,
        "mcp-login-user",
        "wrong-password-123",
    )
    .await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    let mcp_after_login_lock = mcp_from(&app, peer_a, &login_client).await;
    assert_ne!(
        mcp_after_login_lock.status,
        StatusCode::TOO_MANY_REQUESTS,
        "login lock must not consume MCP bucket"
    );
}

#[tokio::test]
async fn mcp_rate_limit_ignores_spoofed_xff_from_untrusted_peer() {
    let app = TestApp::new("mcp-untrusted").await;
    let _ = app.bootstrap_admin("mcp-untrusted").await;
    let peer = sock("127.0.0.1");
    let spoof = [("x-forwarded-for", "198.51.100.9")];
    let mut limited = false;
    for _ in 0..200 {
        let response = mcp_from(&app, peer, &spoof).await;
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
    }
    assert!(limited, "expected MCP rate limit to trigger");
    let other_spoof = mcp_from(&app, peer, &[("x-forwarded-for", "198.51.100.10")]).await;
    assert_eq!(
        other_spoof.status,
        StatusCode::TOO_MANY_REQUESTS,
        "untrusted XFF must be ignored so spoofed IPs share the peer bucket"
    );
}
