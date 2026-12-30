//! M2 集成测试：`cookiecloud.blacklist` 严格写时校验与 `auth.api_token` 空白拒绝。

mod common;

use axum::http::Method;
use common::{Auth, TestApp};
use serde_json::{Value, json};

async fn put_setting(app: &TestApp, token: &str, key: &str, value: Value) -> common::HttpResponse {
    app.request(
        Method::PUT,
        &format!("/api/v1/system/settings/{key}"),
        Auth::Bearer(token),
        Some(&value),
    )
    .await
}

async fn get_setting(app: &TestApp, token: &str, key: &str) -> Value {
    app.request(
        Method::GET,
        &format!("/api/v1/system/settings/{key}"),
        Auth::Bearer(token),
        None,
    )
    .await
    .json()
}

#[tokio::test]
async fn cookiecloud_blacklist_write_validation_and_shape_preservation() {
    let app = TestApp::new("blacklist-api").await;
    let (admin, _) = app.bootstrap_admin("blacklist-api").await;
    let token = admin.access_token.as_str();

    // 数组形态：64 项通过、65 项拒绝。
    let at_limit: Vec<String> = (0..64).map(|index| format!("d{index}.com")).collect();
    let ok = put_setting(&app, token, "cookiecloud.blacklist", json!(at_limit)).await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    let stored = get_setting(&app, token, "cookiecloud.blacklist").await;
    assert_eq!(stored["value"], json!(at_limit), "array shape preserved");
    let mut over_limit = at_limit.clone();
    over_limit.push("overflow.com".to_owned());
    let rejected = put_setting(&app, token, "cookiecloud.blacklist", json!(over_limit)).await;
    assert_eq!(
        rejected.status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get_setting(&app, token, "cookiecloud.blacklist").await["value"],
        json!(at_limit),
        "rejected write must not overwrite stored value"
    );

    // 数组元素不按逗号拆分，且保留原字符串形态。
    let comma_entry = json!(["a.com,b.com", " b.com "]);
    let ok = put_setting(&app, token, "cookiecloud.blacklist", comma_entry.clone()).await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    assert_eq!(
        get_setting(&app, token, "cookiecloud.blacklist").await["value"],
        comma_entry
    );

    // 非字符串数组元素：422 且精确定位 ["body","value",i]。
    let rejected = put_setting(
        &app,
        token,
        "cookiecloud.blacklist",
        json!(["ok.com", 42, null]),
    )
    .await;
    assert_eq!(
        rejected.status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );
    let body = rejected.json();
    assert_eq!(body["details"][0]["location"][0], "body");
    assert_eq!(body["details"][0]["location"][1], "value");
    assert_eq!(body["details"][0]["location"][2], "1");

    // UTF-8 字节边界：253 字节通过，254 字节拒绝（数组与字符串形态）。
    let at_bytes = format!("{}x", "é".repeat(126));
    assert_eq!(at_bytes.len(), 253);
    let over_bytes = format!("{at_bytes}x");
    assert_eq!(over_bytes.len(), 254);
    let ok = put_setting(
        &app,
        token,
        "cookiecloud.blacklist",
        json!([at_bytes.clone()]),
    )
    .await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    let rejected = put_setting(
        &app,
        token,
        "cookiecloud.blacklist",
        json!([over_bytes.clone()]),
    )
    .await;
    assert_eq!(
        rejected.status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );
    let body = rejected.json();
    assert_eq!(body["details"][0]["location"][0], "body");
    assert_eq!(body["details"][0]["location"][1], "value");
    assert_eq!(body["details"][0]["location"][2], "0");
    let ok = put_setting(&app, token, "cookiecloud.blacklist", json!(at_bytes)).await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    let rejected = put_setting(&app, token, "cookiecloud.blacklist", json!(over_bytes)).await;
    assert_eq!(
        rejected.status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );

    // 字符串形态：按逗号拆分，64 项通过、65 项拒绝，且保留字符串形态。
    let string_at_limit = (0..64)
        .map(|index| format!("s{index}.com"))
        .collect::<Vec<_>>()
        .join(",");
    let ok = put_setting(&app, token, "cookiecloud.blacklist", json!(string_at_limit)).await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    assert_eq!(
        get_setting(&app, token, "cookiecloud.blacklist").await["value"],
        json!(string_at_limit),
        "string shape preserved"
    );
    let string_over_limit = format!("{string_at_limit},overflow.com");
    let rejected = put_setting(
        &app,
        token,
        "cookiecloud.blacklist",
        json!(string_over_limit),
    )
    .await;
    assert_eq!(
        rejected.status,
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    );

    // 空值/空数组/空字符串允许；顶层其它类型拒绝。
    for value in [json!(null), json!(""), json!([]), json!(" a.com , b.com ")] {
        let ok = put_setting(&app, token, "cookiecloud.blacklist", value.clone()).await;
        assert_eq!(
            ok.status,
            axum::http::StatusCode::NO_CONTENT,
            "value {value}: {}",
            ok.text()
        );
    }
    for value in [json!(123), json!(true), json!({"a": 1})] {
        let rejected = put_setting(&app, token, "cookiecloud.blacklist", value).await;
        assert_eq!(
            rejected.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[tokio::test]
async fn auth_api_token_rejects_blank_and_surrounding_whitespace() {
    let app = TestApp::new("api-token-space").await;
    let (admin, _) = app.bootstrap_admin("api-token-space").await;
    let token = admin.access_token.as_str();

    for value in [
        json!("                "),
        json!("\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t"),
        json!("  token-1234567890"),
        json!("token-1234567890  "),
        json!(" token-1234567890 "),
    ] {
        let rejected = put_setting(&app, token, "auth.api_token", value.clone()).await;
        assert_eq!(
            rejected.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "value {value:?} must be rejected: {}",
            rejected.text()
        );
    }

    let valid = "token-1234567890";
    let ok = put_setting(&app, token, "auth.api_token", json!(valid)).await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    let stored = get_setting(&app, token, "auth.api_token").await;
    assert_eq!(stored["configured"], true);
    assert_eq!(stored["sensitive"], true);
    assert!(!stored.to_string().contains(valid));
}

#[tokio::test]
async fn api_token_validation_is_consistent_between_initialization_and_settings() {
    let invalid_tokens = [
        "short-token".to_owned(),
        "a".repeat(15),
        "a".repeat(257),
        format!(" {}", "a".repeat(16)),
        format!("{} ", "a".repeat(16)),
        format!("{} {}", "a".repeat(8), "b".repeat(8)),
        format!("{}\t{}", "a".repeat(8), "b".repeat(8)),
        format!("{}\n{}", "a".repeat(8), "b".repeat(8)),
        format!("{}\u{0001}{}", "a".repeat(8), "b".repeat(8)),
        format!("{}\u{007f}{}", "a".repeat(8), "b".repeat(8)),
        "é".repeat(16),
        "令牌".repeat(8),
    ];
    let valid_tokens = [
        "a".repeat(16),
        "A".repeat(256),
        "abc-_.~+/=0123456789".to_owned(),
    ];

    // 初始化入口：全部非法值 422 且不初始化；合法值 201 并可立即用 X-API-Key 认证。
    let init_app = TestApp::new("api-token-init").await;
    for invalid in &invalid_tokens {
        let response = init_app.initialize("admin", "AdminPass123!", invalid).await;
        assert_eq_status(
            &response,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            invalid,
        );
        let state = init_app
            .request(Method::GET, "/api/v1/auth/initialization", Auth::None, None)
            .await
            .json();
        assert_eq!(
            state["initialized"], false,
            "invalid token must not initialize: {invalid:?}"
        );
    }
    let valid = valid_tokens[0].as_str();
    let created = init_app.initialize("admin", "AdminPass123!", valid).await;
    assert_eq!(
        created.status,
        axum::http::StatusCode::CREATED,
        "{}",
        created.text()
    );
    let me = init_app
        .request(Method::GET, "/api/v1/users/me", Auth::ApiKey(valid), None)
        .await;
    assert_eq!(me.status, axum::http::StatusCode::OK, "{}", me.text());

    // 设置入口：相同非法值 422；合法值 204 且不泄漏明文。
    let settings_app = TestApp::new("api-token-settings").await;
    let (admin, _) = settings_app.bootstrap_admin("api-token-settings").await;
    let token = admin.access_token.as_str();
    for invalid in &invalid_tokens {
        let rejected = put_setting(&settings_app, token, "auth.api_token", json!(invalid)).await;
        assert_eq!(
            rejected.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "settings must reject {invalid:?}: {}",
            rejected.text()
        );
    }
    for valid in &valid_tokens {
        let ok = put_setting(&settings_app, token, "auth.api_token", json!(valid)).await;
        assert_eq!(
            ok.status,
            axum::http::StatusCode::NO_CONTENT,
            "{}",
            ok.text()
        );
        let stored = get_setting(&settings_app, token, "auth.api_token").await;
        assert_eq!(stored["configured"], true);
        assert_eq!(stored["sensitive"], true);
        assert!(!stored.to_string().contains(valid.as_str()));
    }
}

fn assert_eq_status(
    response: &common::HttpResponse,
    expected: axum::http::StatusCode,
    token: &str,
) {
    assert_eq!(
        response.status,
        expected,
        "token {token:?}: {}",
        response.text()
    );
}

#[tokio::test]
async fn cookiecloud_blacklist_rejects_control_characters_and_accepts_max_comma_string() {
    let app = TestApp::new("blacklist-control").await;
    let (admin, _) = app.bootstrap_admin("blacklist-control").await;
    let token = admin.access_token.as_str();

    for value in [
        json!("a.com\nb.com"),
        json!("a.com\tb.com"),
        json!("a.com\x00b.com"),
        json!("a.com\x7fb.com"),
        json!("ok.com,\n"),
        json!(["ok.com", "bad\x01.com"]),
        json!(["\n"]),
    ] {
        let rejected = put_setting(&app, token, "cookiecloud.blacklist", value.clone()).await;
        assert_eq!(
            rejected.status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "value {value:?}: {}",
            rejected.text()
        );
    }
    let ok = put_setting(
        &app,
        token,
        "cookiecloud.blacklist",
        json!(" a.com , 例子.cn , b.com "),
    )
    .await;
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );

    // 65,534 个逗号（JSON 序列化后恰好 65,536 字节）必须线性时间通过。
    let commas = ",".repeat(65_534);
    let started = std::time::Instant::now();
    let ok = put_setting(&app, token, "cookiecloud.blacklist", json!(commas)).await;
    let elapsed = started.elapsed();
    assert_eq!(
        ok.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        ok.text()
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "65,534-comma blacklist PUT took {elapsed:?}"
    );
}
