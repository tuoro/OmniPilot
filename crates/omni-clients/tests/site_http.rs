//! 站点 GET 集成测试：请求头、熔断、限流、并发、重定向与 4 MiB 上限。

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use omni_clients::{
    CircuitState, ClientError, HttpClient, MAX_RESPONSE_BYTES, SITE_CONTROL_MAX_CAPACITY,
    SiteHttpRequest, SiteRateLimits,
};
use support::{MockResponse, MockServer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

fn mock_url(server: &MockServer, path: &str) -> Url {
    Url::parse(&format!("{}{path}", server.base_url())).expect("mock url parses")
}

fn request<'a>(site_id: i64, url: &'a Url, timeout: Duration) -> SiteHttpRequest<'a> {
    SiteHttpRequest {
        site_id,
        url,
        cookie: None,
        user_agent: None,
        apikey: None,
        token: None,
        extra_headers: &[],
        timeout,
        limits: SiteRateLimits::default(),
        secrets: &[],
    }
}

#[tokio::test]
async fn site_get_sends_site_credentials_and_returns_metadata() {
    let server = MockServer::start(|_| {
        MockResponse::text(200, "hello").header("Content-Type", "text/html; charset=utf-8")
    })
    .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/torrents.php?search=x");
    let extra = [("X-Extra", "yes")];
    let response = client
        .site_get(SiteHttpRequest {
            site_id: 11,
            url: &url,
            cookie: Some("sid=SECRET_COOKIE"),
            user_agent: Some("OmniPilotTest/1.0"),
            apikey: Some("SECRET_APIKEY"),
            token: Some("SECRET_TOKEN"),
            extra_headers: &extra,
            timeout: Duration::from_secs(5),
            limits: SiteRateLimits::default(),
            secrets: &[],
        })
        .await
        .expect("site get succeeds");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"hello");
    assert_eq!(
        response.content_type.as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(response.final_url, url);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let headers = &requests[0].headers;
    assert_eq!(
        headers.get("cookie").map(String::as_str),
        Some("sid=SECRET_COOKIE")
    );
    assert_eq!(
        headers.get("user-agent").map(String::as_str),
        Some("OmniPilotTest/1.0")
    );
    assert_eq!(
        headers.get("x-api-key").map(String::as_str),
        Some("SECRET_APIKEY")
    );
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer SECRET_TOKEN")
    );
    assert_eq!(headers.get("x-extra").map(String::as_str), Some("yes"));
}

#[tokio::test]
async fn site_get_redacts_secrets_and_opens_breaker_after_repeated_5xx() {
    let server = MockServer::start(|_| {
        MockResponse::text(
            503,
            "busy cookie sid=SECRET_COOKIE token SECRET_TOKEN header SECRET_HEADER passed SECRET_PASSED",
        )
    })
    .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/busy");
    let extra = [("X-Auth-Token", "SECRET_HEADER")];
    for _ in 0..5 {
        let error = client
            .site_get(SiteHttpRequest {
                site_id: 42,
                url: &url,
                cookie: Some("sid=SECRET_COOKIE"),
                user_agent: None,
                apikey: None,
                token: Some("SECRET_TOKEN"),
                extra_headers: &extra,
                timeout: Duration::from_secs(5),
                limits: SiteRateLimits::default(),
                secrets: &["SECRET_PASSED"],
            })
            .await
            .expect_err("503 is an error");
        assert!(
            matches!(error, ClientError::Status { status: 503, .. }),
            "unexpected error: {error:?}"
        );
        let text = error.to_string();
        for secret in [
            "SECRET_COOKIE",
            "SECRET_TOKEN",
            "SECRET_HEADER",
            "SECRET_PASSED",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {text}");
        }
        assert!(text.contains("[REDACTED]"), "not redacted: {text}");
    }
    assert_eq!(server.request_count(), 5);
    let error = client
        .site_get(request(42, &url, Duration::from_secs(5)))
        .await
        .expect_err("breaker is open");
    assert!(
        matches!(&error, ClientError::CircuitOpen(site) if site == "site:42"),
        "unexpected error: {error:?}"
    );
    assert_eq!(server.request_count(), 5);
}

#[tokio::test]
async fn site_get_4xx_is_healthy_and_does_not_open_breaker() {
    let server = MockServer::start(|_| MockResponse::text(404, "missing")).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/missing");
    for _ in 0..6 {
        let error = client
            .site_get(request(7, &url, Duration::from_secs(5)))
            .await
            .expect_err("404 is an error");
        assert!(
            matches!(error, ClientError::Status { status: 404, .. }),
            "unexpected error: {error:?}"
        );
    }
    assert_eq!(server.request_count(), 6);
    assert_eq!(
        client
            .controls()
            .state(7, SiteRateLimits::default())
            .breaker
            .state(),
        CircuitState::Closed
    );
}

#[tokio::test]
async fn rate_limited_wait_timeout_does_not_trip_breaker() {
    let server = MockServer::start(|_| MockResponse::text(200, "ok")).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/ok");
    let limits = SiteRateLimits {
        interval_secs: None,
        count: None,
        min_interval_secs: Some(60),
    };
    let first = client
        .site_get(SiteHttpRequest {
            limits: limits.clone(),
            ..request(77, &url, Duration::from_secs(5))
        })
        .await
        .expect("first request is allowed");
    assert_eq!(first.status, 200);
    for _ in 0..6 {
        let error = client
            .site_get(SiteHttpRequest {
                limits: limits.clone(),
                ..request(77, &url, Duration::from_millis(50))
            })
            .await
            .expect_err("rate limited within timeout budget");
        assert!(
            matches!(error, ClientError::RateLimited { retry_after_ms } if retry_after_ms > 0),
            "unexpected error: {error:?}"
        );
    }
    assert_eq!(server.request_count(), 1);
    assert_eq!(
        client
            .controls()
            .state(77, SiteRateLimits::default())
            .breaker
            .state(),
        CircuitState::Closed
    );
}

#[tokio::test]
async fn timeouts_count_as_site_failures_and_open_breaker() {
    let server =
        MockServer::start(|_| MockResponse::text(200, "slow").delay(Duration::from_millis(400)))
            .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/slow");
    for _ in 0..5 {
        let error = client
            .site_get(request(9, &url, Duration::from_millis(40)))
            .await
            .expect_err("timeout is an error");
        assert!(
            matches!(error, ClientError::Timeout(_)),
            "unexpected error: {error:?}"
        );
    }
    let error = client
        .site_get(request(9, &url, Duration::from_secs(5)))
        .await
        .expect_err("breaker is open after five timeouts");
    assert!(
        matches!(&error, ClientError::CircuitOpen(site) if site == "site:9"),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn site_get_rejects_oversized_bodies_and_counts_them_as_failures() {
    let server =
        MockServer::start(|_| MockResponse::new(200).body(vec![b'x'; MAX_RESPONSE_BYTES + 1]))
            .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/big");
    let error = client
        .site_get(request(21, &url, Duration::from_secs(10)))
        .await
        .expect_err("oversized body is rejected");
    assert!(
        matches!(error, ClientError::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        client
            .controls()
            .state(21, SiteRateLimits::default())
            .breaker
            .state(),
        CircuitState::Closed
    );
    for _ in 0..4 {
        let _ = client
            .site_get(request(21, &url, Duration::from_secs(10)))
            .await
            .expect_err("still oversized");
    }
    assert!(
        client
            .site_get(request(21, &url, Duration::from_secs(10)))
            .await
            .is_err()
    );
    assert!(
        matches!(
            client
                .site_get(request(21, &url, Duration::from_secs(10)))
                .await,
            Err(ClientError::CircuitOpen(_))
        ),
        "five oversized responses must open the breaker"
    );
}

#[tokio::test]
async fn breakers_are_isolated_between_sites() {
    let server = MockServer::start(|request| {
        if request.path == "/bad" {
            MockResponse::text(500, "broken")
        } else {
            MockResponse::text(200, "fine")
        }
    })
    .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let bad = mock_url(&server, "/bad");
    let good = mock_url(&server, "/good");
    for _ in 0..5 {
        let _ = client
            .site_get(request(1, &bad, Duration::from_secs(5)))
            .await
            .expect_err("500 is an error");
    }
    assert!(matches!(
        client
            .site_get(request(1, &bad, Duration::from_secs(5)))
            .await,
        Err(ClientError::CircuitOpen(_))
    ));
    let response = client
        .site_get(request(2, &bad, Duration::from_secs(5)))
        .await
        .expect_err("site 2 has its own breaker, so the 500 is returned as Status");
    assert!(
        matches!(response, ClientError::Status { status: 500, .. }),
        "unexpected error: {response:?}"
    );
    let response = client
        .site_get(request(2, &good, Duration::from_secs(5)))
        .await
        .expect("healthy path");
    assert_eq!(response.body, b"fine");
}

#[tokio::test]
async fn site_rate_limiter_spaces_real_requests() {
    let server = MockServer::start(|_| MockResponse::text(200, "ok")).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/ok");
    let limits = SiteRateLimits {
        interval_secs: None,
        count: None,
        min_interval_secs: Some(1),
    };
    let started = Instant::now();
    for _ in 0..2 {
        let response = client
            .site_get(SiteHttpRequest {
                limits: limits.clone(),
                ..request(33, &url, Duration::from_secs(5))
            })
            .await
            .expect("request within timeout budget");
        assert_eq!(response.status, 200);
    }
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(950), "elapsed {elapsed:?}");
    assert_eq!(server.request_count(), 2);
}

/// 记录并发峰值的极简 HTTP 服务（每个连接读取请求头后延迟响应）。
struct ConcurrencyServer {
    addr: SocketAddr,
    peak: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

impl ConcurrencyServer {
    async fn start(delay: Duration) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("listener binds");
        let addr = listener.local_addr().expect("listener has an address");
        let peak = Arc::new(AtomicUsize::new(0));
        let task_peak = Arc::clone(&peak);
        let handle = tokio::spawn(async move {
            let active = Arc::new(AtomicUsize::new(0));
            loop {
                let Ok((mut stream, _peer)) = listener.accept().await else {
                    break;
                };
                let active = Arc::clone(&active);
                let peak = Arc::clone(&task_peak);
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 2048];
                    let _ = stream.read(&mut buffer).await;
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    let response =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Self { addr, peak, handle }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://{}{path}", self.addr)).expect("server url parses")
    }
}

impl Drop for ConcurrencyServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[tokio::test]
async fn site_get_limits_per_site_concurrency_to_four() {
    let server = ConcurrencyServer::start(Duration::from_millis(120)).await;
    let client = HttpClient::new(32, 8).expect("http client builds");
    let url = server.url("/x");
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let client = client.clone();
        let url = url.clone();
        tasks.push(tokio::spawn(async move {
            client
                .site_get(request(5, &url, Duration::from_secs(10)))
                .await
        }));
    }
    for task in tasks {
        task.await
            .expect("task does not panic")
            .expect("site get succeeds");
    }
    let peak = server.peak.load(Ordering::SeqCst);
    assert!(peak <= 4, "per-site semaphore exceeded: peak {peak}");
    assert!(peak >= 2, "requests did not overlap: peak {peak}");
}

#[tokio::test]
async fn same_host_redirects_are_followed() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/start" => MockResponse::new(302).header("Location", "/final"),
        "/final" => MockResponse::text(200, "done"),
        _ => MockResponse::text(404, "missing"),
    })
    .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/start");
    let response = client
        .site_get(request(13, &url, Duration::from_secs(5)))
        .await
        .expect("same-host redirect is followed");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"done");
    assert_eq!(response.final_url, mock_url(&server, "/final"));
    assert_eq!(server.paths(), vec!["/start", "/final"]);
}

#[tokio::test]
async fn cross_host_redirect_is_blocked_without_leaking_credentials() {
    let target = MockServer::start(|_| MockResponse::text(200, "stolen")).await;
    let location = target.base_url().replace("127.0.0.1", "localhost") + "/steal";
    let redirector = MockServer::start(move |_| {
        MockResponse::new(302)
            .header("Location", &location)
            .header("Set-Cookie", "x=1")
    })
    .await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&redirector, "/start");
    let error = client
        .site_get(SiteHttpRequest {
            site_id: 14,
            url: &url,
            cookie: Some("sid=SECRET_COOKIE"),
            user_agent: Some("OmniPilotTest/1.0"),
            apikey: Some("SECRET_APIKEY"),
            token: Some("SECRET_TOKEN"),
            extra_headers: &[],
            timeout: Duration::from_secs(5),
            limits: SiteRateLimits::default(),
            secrets: &["SECRET_PASSED"],
        })
        .await
        .expect_err("cross-host redirect must be blocked");
    assert!(
        matches!(error, ClientError::Http(_)),
        "unexpected error: {error:?}"
    );
    let text = error.to_string();
    for secret in [
        "SECRET_COOKIE",
        "SECRET_APIKEY",
        "SECRET_TOKEN",
        "SECRET_PASSED",
    ] {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }
    assert_eq!(target.request_count(), 0, "cross-host target was contacted");
    assert_eq!(redirector.request_count(), 1);
}

#[tokio::test]
async fn same_host_different_port_redirect_is_blocked_without_leaking_credentials() {
    let target = MockServer::start(|_| MockResponse::text(200, "stolen")).await;
    let location = format!("{}/steal", target.base_url());
    let redirector =
        MockServer::start(move |_| MockResponse::new(302).header("Location", &location)).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&redirector, "/start");
    let error = client
        .site_get(SiteHttpRequest {
            site_id: 15,
            url: &url,
            cookie: Some("sid=SECRET_COOKIE"),
            user_agent: Some("OmniPilotTest/1.0"),
            apikey: Some("SECRET_APIKEY"),
            token: Some("SECRET_TOKEN"),
            extra_headers: &[],
            timeout: Duration::from_secs(5),
            limits: SiteRateLimits::default(),
            secrets: &["SECRET_PASSED"],
        })
        .await
        .expect_err("same-host cross-port redirect must be blocked");
    assert!(
        matches!(error, ClientError::Http(_)),
        "unexpected error: {error:?}"
    );
    let text = error.to_string();
    for secret in [
        "SECRET_COOKIE",
        "SECRET_APIKEY",
        "SECRET_TOKEN",
        "SECRET_PASSED",
    ] {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }
    assert_eq!(
        target.request_count(),
        0,
        "the second port must never receive the request"
    );
    assert_eq!(redirector.request_count(), 1);
}

#[tokio::test]
async fn site_get_with_parses_while_site_permit_is_held() {
    let server = MockServer::start(|_| MockResponse::text(200, "hello world")).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/parse");
    let state = client.controls().state(51, SiteRateLimits::default());
    assert_eq!(state.semaphore.available_permits(), 4);
    let parsed = client
        .site_get_with(request(51, &url, Duration::from_secs(5)), |response| {
            assert_eq!(
                state.semaphore.available_permits(),
                3,
                "the per-site permit must still be held while parse runs"
            );
            Ok(response.body.len())
        })
        .await
        .expect("parse succeeds");
    assert_eq!(parsed, 11);
    assert_eq!(state.semaphore.available_permits(), 4);
}

#[tokio::test]
async fn site_get_with_redacts_parse_errors_and_keeps_breaker_healthy() {
    let server = MockServer::start(|_| MockResponse::text(200, "body")).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/parse");
    let extra = [("X-Auth-Token", "SECRET_HEADER")];
    for _ in 0..6 {
        let error = client
            .site_get_with(
                SiteHttpRequest {
                    site_id: 52,
                    url: &url,
                    cookie: Some("sid=SECRET_COOKIE"),
                    user_agent: None,
                    apikey: Some("SECRET_APIKEY"),
                    token: Some("SECRET_TOKEN"),
                    extra_headers: &extra,
                    timeout: Duration::from_secs(5),
                    limits: SiteRateLimits::default(),
                    secrets: &["SECRET_PASSED"],
                },
                |_response| -> Result<(), ClientError> {
                    Err(ClientError::InvalidResponse(
                        "parse failed for sid=SECRET_COOKIE SECRET_APIKEY SECRET_TOKEN SECRET_HEADER SECRET_PASSED"
                            .to_owned(),
                    ))
                },
            )
            .await
            .expect_err("parse error is returned");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "unexpected error: {error:?}"
        );
        let text = error.to_string();
        for secret in [
            "SECRET_COOKIE",
            "SECRET_APIKEY",
            "SECRET_TOKEN",
            "SECRET_HEADER",
            "SECRET_PASSED",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {text}");
        }
        assert!(text.contains("[REDACTED]"), "not redacted: {text}");
    }
    // 2xx 但 parse 失败不算站点失败：6 次后熔断器仍然关闭。
    assert_eq!(
        client
            .controls()
            .state(52, SiteRateLimits::default())
            .breaker
            .state(),
        CircuitState::Closed
    );
    assert_eq!(server.request_count(), 6);
}

#[tokio::test]
async fn site_get_redacts_secrets_before_truncating_error_body() {
    let cookie = "sid=SECRET_COOKIE_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let apikey = "SECRET_APIKEY_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    // 403 响应体：通用脱敏的 passkey 参数 + 跨过 256 字符边界的 cookie 与 apikey。
    let body = format!(
        "passkey=SECRET_PASSKEY_0123456789 {} {cookie} apikey={apikey}",
        "x".repeat(210)
    );
    let server = MockServer::start(move |_| MockResponse::text(403, &body)).await;
    let client = HttpClient::new(8, 4).expect("http client builds");
    let url = mock_url(&server, "/forbidden");
    let error = client
        .site_get(SiteHttpRequest {
            site_id: 53,
            url: &url,
            cookie: Some(cookie),
            user_agent: None,
            apikey: Some(apikey),
            token: None,
            extra_headers: &[],
            timeout: Duration::from_secs(5),
            limits: SiteRateLimits::default(),
            secrets: &[],
        })
        .await
        .expect_err("403 is an error");
    assert!(
        matches!(error, ClientError::Status { status: 403, .. }),
        "unexpected error: {error:?}"
    );
    let text = error.to_string();
    assert!(!text.contains("SECRET"), "secret residue: {text}");
    assert!(text.contains("passkey=[REDACTED]"), "{text}");
    assert!(
        text.matches("[REDACTED]").count() >= 2,
        "cookie/apikey were not redacted as full values: {text}"
    );
    // 完整原文远长于 256 字符；脱敏后才截断（消息部分 256 字符 + 省略号）。
    let message = text
        .strip_prefix("provider returned HTTP 403: ")
        .expect("status message prefix is present");
    assert_eq!(message.chars().count(), 257, "{message}");
    assert!(message.ends_with('…'), "{message}");
}

#[tokio::test]
async fn controls_registry_tracks_and_evicts_site_state() {
    let client = HttpClient::new(4, 2).expect("http client builds");
    let registry = client.controls();
    assert!(registry.is_empty());
    let state = registry.state(3, SiteRateLimits::default());
    assert_eq!(registry.len(), 1);
    assert!(Arc::ptr_eq(
        &state,
        &client.controls().state(3, SiteRateLimits::default())
    ));
    client.evict_site(3);
    let fresh = client.controls().state(3, SiteRateLimits::default());
    assert!(!Arc::ptr_eq(&state, &fresh));
    registry.clear();
    assert!(registry.is_empty());
    assert_eq!(SITE_CONTROL_MAX_CAPACITY, 512);
}

#[test]
fn site_http_request_debug_redacts_credentials_and_url() {
    let url =
        Url::parse("https://example.test/rss?passkey=SECRET_RSS_PASSKEY").expect("url parses");
    let extra = [("X-Auth", "SECRET_EXTRA_HEADER")];
    let request = SiteHttpRequest {
        site_id: 77,
        url: &url,
        cookie: Some("SECRET_COOKIE_VALUE"),
        user_agent: Some("SecretAgent/1.0"),
        apikey: Some("SECRET_APIKEY_VALUE"),
        token: Some("SECRET_TOKEN_VALUE"),
        extra_headers: &extra,
        timeout: Duration::from_secs(3),
        limits: SiteRateLimits::default(),
        secrets: &["SECRET_PASSED_VALUE"],
    };
    let rendered = format!("{request:?}");
    for secret in [
        "SECRET_RSS_PASSKEY",
        "SECRET_COOKIE_VALUE",
        "SecretAgent/1.0",
        "SECRET_APIKEY_VALUE",
        "SECRET_TOKEN_VALUE",
        "SECRET_EXTRA_HEADER",
        "SECRET_PASSED_VALUE",
    ] {
        assert!(
            !rendered.contains(secret),
            "debug leaked {secret}: {rendered}"
        );
    }
    assert!(
        rendered.contains("[REDACTED]"),
        "debug not redacted: {rendered}"
    );
    assert!(
        rendered.contains("X-Auth"),
        "header key should remain visible"
    );
}

#[test]
fn site_http_response_debug_redacts_url_and_body() {
    let response = omni_clients::SiteHttpResponse {
        status: 200,
        final_url: Url::parse("https://example.test/rss?passkey=SECRET_RSS_PASSKEY")
            .expect("url parses"),
        content_type: Some("text/html".to_owned()),
        body: b"SECRET_COOKIE_VALUE".to_vec(),
    };
    let rendered = format!("{response:?}");
    assert!(
        !rendered.contains("SECRET_RSS_PASSKEY"),
        "url leaked: {rendered}"
    );
    assert!(
        !rendered.contains("SECRET_COOKIE_VALUE"),
        "body leaked: {rendered}"
    );
    assert!(
        rendered.contains("body_len"),
        "body length missing: {rendered}"
    );
}
