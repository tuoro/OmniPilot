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
