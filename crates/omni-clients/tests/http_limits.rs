//! HttpClient 响应体上限与信号量集成测试。

mod support;

use std::time::Duration;

use omni_clients::{ClientError, HttpClient, MAX_RESPONSE_BYTES, ProviderKind};
use support::{MockResponse, MockServer};
use url::Url;

fn mock_url(server: &MockServer, path: &str) -> Url {
    Url::parse(&format!("{}{path}", server.base_url())).expect("mock url parses")
}

#[tokio::test]
async fn oversized_content_length_is_rejected_before_buffering() {
    let server =
        MockServer::start(|_| MockResponse::new(200).body(vec![b'x'; MAX_RESPONSE_BYTES + 1]))
            .await;
    let client = HttpClient::new(4, 2).expect("http client builds");
    let error = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/oversized"),
            &[],
            Duration::from_secs(5),
            &[],
        )
        .await
        .expect_err("oversized Content-Length must be rejected");
    assert!(
        matches!(error, ClientError::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn oversized_streaming_body_is_rejected_without_content_length() {
    let server = MockServer::start(|_| {
        MockResponse::new(200)
            .body(vec![b'x'; MAX_RESPONSE_BYTES + 1])
            .chunked()
    })
    .await;
    let client = HttpClient::new(4, 2).expect("http client builds");
    let error = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/streamed"),
            &[],
            Duration::from_secs(5),
            &[],
        )
        .await
        .expect_err("chunked body over the limit must be rejected");
    assert!(
        matches!(error, ClientError::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn body_at_and_under_limit_succeeds() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/at" => MockResponse::new(200).body(vec![b'y'; MAX_RESPONSE_BYTES]),
        "/under" => MockResponse::new(200).body(vec![b'z'; MAX_RESPONSE_BYTES - 1]),
        "/chunked-at" => MockResponse::new(200)
            .body(vec![b'w'; MAX_RESPONSE_BYTES])
            .chunked(),
        _ => MockResponse::new(404),
    })
    .await;
    let client = HttpClient::new(4, 2).expect("http client builds");
    let timeout = Duration::from_secs(10);

    let at_limit = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/at"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect("body at the limit succeeds");
    assert_eq!(at_limit.len(), MAX_RESPONSE_BYTES);

    let under_limit = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/under"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect("body under the limit succeeds");
    assert_eq!(under_limit.len(), MAX_RESPONSE_BYTES - 1);

    let chunked_at_limit = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/chunked-at"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect("chunked body at the limit succeeds");
    assert_eq!(chunked_at_limit.len(), MAX_RESPONSE_BYTES);
}

#[tokio::test]
async fn statuses_map_to_typed_errors_and_json_parses() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/missing" => MockResponse::text(404, "not found"),
        "/boom" => MockResponse::text(500, "server exploded"),
        "/rate" => MockResponse::text(429, "slow down"),
        "/ok" => MockResponse::json(200, serde_json::json!({"ok": true, "value": 3})),
        _ => MockResponse::new(404),
    })
    .await;
    let client = HttpClient::new(4, 2).expect("http client builds");
    let timeout = Duration::from_secs(5);

    let missing = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/missing"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect_err("404 maps to an error");
    assert!(missing.is_not_found(), "unexpected error: {missing:?}");

    let boom = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/boom"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect_err("500 maps to an error");
    assert!(
        matches!(boom, ClientError::Status { status: 500, .. }),
        "unexpected error: {boom:?}"
    );
    assert!(boom.counts_as_provider_failure());

    let rate = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/rate"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect_err("429 maps to an error");
    assert!(
        matches!(rate, ClientError::Status { status: 429, .. }),
        "unexpected error: {rate:?}"
    );
    assert!(!rate.counts_as_provider_failure());

    let value = client
        .get_json(
            ProviderKind::Tmdb,
            &mock_url(&server, "/ok"),
            &[],
            timeout,
            &[],
        )
        .await
        .expect("json parses");
    assert_eq!(value["ok"], true);
    assert_eq!(value["value"], 3);
}

#[tokio::test]
async fn per_source_semaphore_serializes_same_source_requests() {
    let server = MockServer::start(|_| {
        MockResponse::json(200, serde_json::json!({"ok": true})).delay(Duration::from_millis(80))
    })
    .await;
    // 全局 8、单源 1：同一数据源的 3 个并发请求必须被串行化。
    let client = HttpClient::new(8, 1).expect("http client builds");
    let started = tokio::time::Instant::now();
    let mut handles = Vec::new();
    for _ in 0..3 {
        let client = client.clone();
        let url = mock_url(&server, "/slow");
        handles.push(tokio::spawn(async move {
            client
                .get_json(ProviderKind::Tmdb, &url, &[], Duration::from_secs(5), &[])
                .await
        }));
    }
    for handle in handles {
        handle.await.expect("task joins").expect("request succeeds");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(220),
        "per-source limit should serialize three 80ms requests, took {elapsed:?}"
    );
}

#[tokio::test]
async fn unified_deadline_covers_semaphore_wait_and_slow_response_body() {
    let server = MockServer::start(|_| {
        MockResponse::new(200)
            .body(b"slow".to_vec())
            .delay(Duration::from_millis(400))
    })
    .await;
    let client = HttpClient::new(1, 1).expect("http client builds");
    let first_client = client.clone();
    let first_url = mock_url(&server, "/first");
    let first = tokio::spawn(async move {
        first_client
            .get_bytes(
                ProviderKind::Tmdb,
                &first_url,
                &[],
                Duration::from_secs(3),
                &[],
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let started = std::time::Instant::now();
    let error = client
        .get_bytes(
            ProviderKind::Douban,
            &mock_url(&server, "/second"),
            &[],
            Duration::from_millis(120),
            &[],
        )
        .await
        .expect_err("semaphore wait must respect the same deadline");
    let elapsed = started.elapsed();
    assert!(
        matches!(error, ClientError::Timeout(_) | ClientError::Busy(_)),
        "{error:?}"
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "deadline must cover semaphore acquisition, took {elapsed:?}"
    );
    let first = first.await.expect("join").expect("first request");
    assert_eq!(first, b"slow");

    let started = std::time::Instant::now();
    let error = client
        .get_bytes(
            ProviderKind::Tmdb,
            &mock_url(&server, "/slow"),
            &[],
            Duration::from_millis(80),
            &[],
        )
        .await
        .expect_err("slow response must time out");
    let elapsed = started.elapsed();
    assert!(matches!(error, ClientError::Timeout(_)), "{error:?}");
    assert!(
        elapsed < Duration::from_millis(300),
        "timeout must cover response read, took {elapsed:?}"
    );
}

#[tokio::test]
async fn external_post_with_status_returns_real_remote_status_and_body() {
    let server = MockServer::start(|_| {
        MockResponse::new(503)
            .header("Content-Type", "text/plain")
            .body(b"upstream unavailable".to_vec())
    })
    .await;
    let client = HttpClient::new(4, 2).expect("http client builds");
    let url = mock_url(&server, "/webhook");
    let (status, body) = client
        .external_post_with_status(
            "webhook",
            &url,
            &[("Content-Type", "application/json")],
            b"{}",
            Duration::from_secs(2),
            &[],
            true,
        )
        .await
        .expect("raw status");
    assert_eq!(status, 503);
    assert_eq!(body, b"upstream unavailable");
    let error = client
        .external_post(
            "webhook",
            &url,
            &[],
            b"{}",
            Duration::from_secs(2),
            &[],
            true,
        )
        .await
        .expect_err("existing post API still maps non-2xx to error");
    assert!(
        matches!(error, ClientError::Status { status: 503, .. }),
        "{error:?}"
    );
}

#[test]
fn external_url_and_ip_policy_reject_empty_userinfo_and_reserved_ipv6_ranges() {
    use std::net::IpAddr;

    for raw in [
        "2001:2::1",
        "2001:30::1",
        "3fff::1",
        "2001:db8::1",
        "fe80::1",
        "fc00::1",
        "::ffff:127.0.0.1",
    ] {
        let ip: IpAddr = raw.parse().expect("ip parses");
        assert!(!omni_clients::is_public_ip(ip), "must reject {raw}");
    }
    assert!(omni_clients::is_public_ip(
        "2606:4700:4700::1111".parse().expect("public ipv6")
    ));
    // url crate 会丢弃空 userinfo，因此原始字符串入口必须在解析前拒绝。
    assert!(omni_clients::validate_base_url("http://@example.com/api").is_err());
    assert!(omni_clients::validate_external_url_text("http://@example.com/path").is_err());
    let userinfo = Url::parse("http://user@example.com/path").expect("url parses");
    assert!(omni_clients::validate_external_url(&userinfo).is_err());
}
