//! M2 集成测试：`cookiecloud.blacklist` 严格写时校验与 `auth.api_token` 空白拒绝。

mod common;

use axum::http::{Method, StatusCode};
use common::{Auth, TestApp};
use omni_music::TheAudioDbClient;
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

#[tokio::test]
async fn tmdb_empty_secret_clears_setting_and_runtime_credential() {
    let app = TestApp::new("tmdb-empty-secret").await;
    let (admin, _) = app.bootstrap_admin("tmdb-empty-secret").await;
    let token = admin.access_token.as_str();

    for key in ["tmdb.api_key", "tmdb.bearer_token"] {
        let ok = put_setting(&app, token, key, json!("tmdb-secret-value")).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
        assert_eq!(get_setting(&app, token, key).await["configured"], true);
        assert!(app.state.scraper.has_tmdb(), "credential enables TMDB");

        let cleared = put_setting(&app, token, key, json!("")).await;
        assert_eq!(cleared.status, StatusCode::NO_CONTENT, "{}", cleared.text());
        let stored = get_setting(&app, token, key).await;
        assert_eq!(stored["configured"], false, "empty string clears {key}");
        assert_eq!(stored["value"], Value::Null);
        let raw: Option<Option<String>> =
            sqlx::query_scalar("SELECT value FROM system_settings WHERE key = ?")
                .bind(key)
                .fetch_optional(app.state.db.pool())
                .await
                .expect("raw setting row");
        assert_eq!(raw, Some(None), "cleared sensitive value is stored as NULL");
        assert!(
            !app.state.scraper.has_tmdb(),
            "empty string must clear runtime credential"
        );

        // 纯空白同样视为清除。
        let ok = put_setting(&app, token, key, json!("   ")).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
        assert_eq!(get_setting(&app, token, key).await["configured"], false);
        assert!(!app.state.scraper.has_tmdb());
    }
}

#[tokio::test]
async fn shared_http_client_survives_setting_updates_and_deletes() {
    let app = TestApp::new("shared-http").await;
    let (admin, _) = app.bootstrap_admin("shared-http").await;
    let token = admin.access_token.as_str();

    assert!(
        app.state.http.ptr_eq(&app.state.scraper.http_client()),
        "startup must inject the single shared HttpClient into the scraper"
    );
    let controls = app.state.http.controls();
    let site_id = 987_654_i64;
    let _ = controls.state(site_id, omni_clients::SiteRateLimits::default());
    assert_eq!(controls.len(), 1);

    let updates = [
        ("tmdb.api_key", json!("tmdb-key")),
        ("tmdb.base_url", json!("https://api.themoviedb.org/3")),
        ("tmdb.language", json!("en-US")),
        ("douban.enabled", json!(true)),
        ("douban.base_url", json!("https://frodo.douban.com/api/v2")),
        (
            "music.musicbrainz_base_url",
            json!("https://musicbrainz.org/ws/2"),
        ),
        (
            "music.theaudiodb_base_url",
            json!("https://www.theaudiodb.com/api/v1/json"),
        ),
        ("music.theaudiodb_api_key", json!("music-key")),
    ];
    for (key, value) in &updates {
        let response = put_setting(&app, token, key, value.clone()).await;
        assert_eq!(
            response.status,
            StatusCode::NO_CONTENT,
            "{key}: {}",
            response.text()
        );
        assert!(
            app.state.http.ptr_eq(&app.state.scraper.http_client()),
            "PUT {key} must not rebuild the shared HttpClient"
        );
    }
    for (key, _) in &updates {
        let response = app
            .request(
                Method::DELETE,
                &format!("/api/v1/system/settings/{key}"),
                Auth::Bearer(token),
                None,
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::NO_CONTENT,
            "{key}: {}",
            response.text()
        );
        assert!(
            app.state.http.ptr_eq(&app.state.scraper.http_client()),
            "DELETE {key} must not rebuild the shared HttpClient"
        );
    }
    assert!(app.state.http.ptr_eq(&app.state.scraper.http_client()));
    assert_eq!(
        controls.len(),
        1,
        "config refreshes must preserve shared site control state"
    );
}

#[tokio::test]
async fn deleting_absent_setting_is_idempotent_without_events() {
    let app = TestApp::new("delete-absent").await;
    let (admin, _) = app.bootstrap_admin("delete-absent").await;
    let mut events = app.state.events.subscribe();
    for key in [
        "tmdb.api_key",
        "music.musicbrainz_base_url",
        "cookiecloud.host",
    ] {
        let response = app
            .request(
                Method::DELETE,
                &format!("/api/v1/system/settings/{key}"),
                Auth::Bearer(&admin.access_token),
                None,
            )
            .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{key}");
    }
    while let Ok(event) = events.try_recv() {
        assert!(
            event.data.get("key").and_then(Value::as_str) != Some("tmdb.api_key"),
            "deleting absent key must not publish settings_updated"
        );
    }
}

#[tokio::test]
async fn music_theaudiodb_empty_secret_clears_setting_and_runtime_credential() {
    let app = TestApp::new("music-key-empty").await;
    let (admin, _) = app.bootstrap_admin("music-key-empty").await;
    let token = admin.access_token.as_str();
    let key = "music.theaudiodb_api_key";
    let default_client = TheAudioDbClient::new(
        app.state.http.clone(),
        "https://www.theaudiodb.com/api/v1/json".to_owned(),
        None,
        app.state.metadata_cache.clone(),
    );

    let ok = put_setting(&app, token, key, json!("theaudiodb-secret-key")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    let stored = get_setting(&app, token, key).await;
    assert_eq!(stored["configured"], true);
    assert_eq!(stored["sensitive"], true);
    assert!(!stored.to_string().contains("theaudiodb-secret-key"));
    assert_ne!(
        app.state.music.theaudiodb().credential_fingerprint(),
        default_client.credential_fingerprint(),
        "non-empty key must reach runtime"
    );

    for blank in ["", "   "] {
        let ok = put_setting(&app, token, key, json!(blank)).await;
        assert_eq!(
            ok.status,
            StatusCode::NO_CONTENT,
            "blank {blank:?}: {}",
            ok.text()
        );
        let stored = get_setting(&app, token, key).await;
        assert_eq!(stored["configured"], false, "blank {blank:?} clears {key}");
        assert_eq!(stored["value"], Value::Null);
        let raw: Option<String> = sqlx::query_scalar::<_, Option<String>>(
            "SELECT value FROM system_settings WHERE key = ?",
        )
        .bind(key)
        .fetch_one(app.state.db.pool())
        .await
        .expect("raw setting row");
        assert_eq!(
            raw, None,
            "blank sensitive value must be stored as SQL NULL"
        );
        assert_eq!(
            app.state.music.theaudiodb().credential_fingerprint(),
            default_client.credential_fingerprint(),
            "blank {blank:?} must restore runtime default credential"
        );
    }
}

#[tokio::test]
async fn music_same_effective_config_keeps_snapshot_and_unknown_key_does_not_refresh() {
    let app = TestApp::new("music-noop").await;
    let (admin, _) = app.bootstrap_admin("music-noop").await;
    let token = admin.access_token.as_str();
    let key = "music.theaudiodb_api_key";

    let ok = put_setting(&app, token, key, json!("music-key-a")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    let mb_before = app.state.music.musicbrainz();
    let ad_before = app.state.music.theaudiodb();

    let ok = put_setting(&app, token, key, json!("music-key-a")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    assert!(
        std::sync::Arc::ptr_eq(&mb_before, &app.state.music.musicbrainz()),
        "same effective config must keep MusicBrainz snapshot"
    );
    assert!(
        std::sync::Arc::ptr_eq(&ad_before, &app.state.music.theaudiodb()),
        "same effective config must keep TheAudioDB snapshot"
    );

    let ok = put_setting(
        &app,
        token,
        "music.theaudiodb_base_url",
        json!("https://www.theaudiodb.com/api/v1/json/"),
    )
    .await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    assert!(
        std::sync::Arc::ptr_eq(&mb_before, &app.state.music.musicbrainz()),
        "trailing slash must not change effective config"
    );
    assert!(
        std::sync::Arc::ptr_eq(&ad_before, &app.state.music.theaudiodb()),
        "trailing slash must not change effective config"
    );

    let ok = put_setting(&app, token, key, json!("music-key-b")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    let mb_changed = app.state.music.musicbrainz();
    let ad_changed = app.state.music.theaudiodb();
    assert!(!std::sync::Arc::ptr_eq(&mb_before, &mb_changed));
    assert!(!std::sync::Arc::ptr_eq(&ad_before, &ad_changed));

    // 损坏已知音乐键旧行，证明未知 music.* 键走通用路径、不触发音乐配置读取/刷新。
    sqlx::query(
        "INSERT INTO system_settings (key, value) VALUES ('music.musicbrainz_base_url', 'enc:v1:corrupt') \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .execute(app.state.db.pool())
    .await
    .expect("corrupt known music key");
    let ok = put_setting(&app, token, "music.foo", json!("bar")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    assert!(std::sync::Arc::ptr_eq(
        &mb_changed,
        &app.state.music.musicbrainz()
    ));
    assert!(std::sync::Arc::ptr_eq(
        &ad_changed,
        &app.state.music.theaudiodb()
    ));
    let deleted = app
        .request(
            Method::DELETE,
            "/api/v1/system/settings/music.foo",
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(std::sync::Arc::ptr_eq(
        &mb_changed,
        &app.state.music.musicbrainz()
    ));
    assert!(std::sync::Arc::ptr_eq(
        &ad_changed,
        &app.state.music.theaudiodb()
    ));
}

async fn corrupt_setting_row(app: &TestApp, key: &str, raw: &str) {
    sqlx::query("UPDATE system_settings SET value = ? WHERE key = ?")
        .bind(raw)
        .bind(key)
        .execute(app.state.db.pool())
        .await
        .expect("corrupt setting row");
}

async fn setting_exists(app: &TestApp, key: &str) -> bool {
    app.state
        .system_settings
        .exists(key)
        .await
        .expect("setting exists")
}

#[tokio::test]
async fn corrupt_setting_rows_can_be_overwritten_or_deleted() {
    let app = TestApp::new("corrupt-settings").await;
    let (admin, _) = app.bootstrap_admin("corrupt-settings").await;
    let token = admin.access_token.as_str();

    // 敏感 scraper 键：损坏密文可覆盖、可删除。
    let key = "tmdb.api_key";
    let ok = put_setting(&app, token, key, json!("old-key")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    corrupt_setting_row(&app, key, "enc:v1:not-a-valid-ciphertext").await;
    assert!(
        app.state.system_settings.get(key).await.is_err(),
        "corrupt row must fail normal read"
    );
    let replaced = put_setting(&app, token, key, json!("new-key")).await;
    assert_eq!(
        replaced.status,
        StatusCode::NO_CONTENT,
        "{}",
        replaced.text()
    );
    assert_eq!(get_setting(&app, token, key).await["configured"], true);
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!setting_exists(&app, key).await);

    // 公开 scraper 键：损坏 JSON 可覆盖、可删除。
    let key = "tmdb.language";
    let ok = put_setting(&app, token, key, json!("en-US")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    corrupt_setting_row(&app, key, "{not-json").await;
    assert!(app.state.system_settings.get(key).await.is_err());
    let replaced = put_setting(&app, token, key, json!("fr-FR")).await;
    assert_eq!(
        replaced.status,
        StatusCode::NO_CONTENT,
        "{}",
        replaced.text()
    );
    assert_eq!(get_setting(&app, token, key).await["value"], json!("fr-FR"));
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!setting_exists(&app, key).await);

    // 敏感音乐键：损坏密文可覆盖、可删除。
    let key = "music.theaudiodb_api_key";
    let ok = put_setting(&app, token, key, json!("old-music-key")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    corrupt_setting_row(&app, key, "enc:v1:not-a-valid-ciphertext").await;
    assert!(app.state.system_settings.get(key).await.is_err());
    let replaced = put_setting(&app, token, key, json!("new-music-key")).await;
    assert_eq!(
        replaced.status,
        StatusCode::NO_CONTENT,
        "{}",
        replaced.text()
    );
    assert_eq!(get_setting(&app, token, key).await["configured"], true);
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!setting_exists(&app, key).await);

    // 公开音乐键：损坏 JSON 可覆盖、可删除。
    let key = "music.musicbrainz_base_url";
    let ok = put_setting(&app, token, key, json!("https://musicbrainz.org/ws/2")).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT, "{}", ok.text());
    corrupt_setting_row(&app, key, "{not-json").await;
    assert!(app.state.system_settings.get(key).await.is_err());
    let replaced = put_setting(&app, token, key, json!("https://musicbrainz.org/ws/2")).await;
    assert_eq!(
        replaced.status,
        StatusCode::NO_CONTENT,
        "{}",
        replaced.text()
    );
    assert_eq!(
        get_setting(&app, token, key).await["configured"],
        true,
        "overwritten music base URL must be readable"
    );
    assert_eq!(
        app.state
            .system_settings
            .get(key)
            .await
            .expect("stored music base URL")
            .expect("value"),
        json!("https://musicbrainz.org/ws/2")
    );
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!setting_exists(&app, key).await);

    // 通用键：损坏密文可覆盖、可删除（不触发配置读取）。
    let key = "music.foo";
    let ok = put_setting(&app, token, key, json!("old-value")).await;
    assert_eq_no_content(&ok);
    corrupt_setting_row(&app, key, "enc:v1:not-a-valid-ciphertext").await;
    let replaced = put_setting(&app, token, key, json!("new-value")).await;
    assert_eq_no_content(&replaced);
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/system/settings/{key}"),
            Auth::Bearer(token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!setting_exists(&app, key).await);
}

#[tokio::test]
async fn corrupt_setting_rows_can_be_deleted_directly() {
    let app = TestApp::new("corrupt-settings-delete").await;
    let (admin, _) = app.bootstrap_admin("corrupt-settings-delete").await;
    let token = admin.access_token.as_str();
    let cases = [
        (
            "tmdb.api_key",
            "enc:v1:not-a-valid-ciphertext",
            json!("seed-key"),
        ),
        ("tmdb.language", "{not-json", json!("en-US")),
        (
            "music.theaudiodb_api_key",
            "enc:v1:not-a-valid-ciphertext",
            json!("seed-music-key"),
        ),
        (
            "music.musicbrainz_base_url",
            "{not-json",
            json!("https://musicbrainz.org/ws/2"),
        ),
        (
            "music.foo",
            "enc:v1:not-a-valid-ciphertext",
            json!("seed-value"),
        ),
    ];
    for (key, corrupt_raw, seed) in cases {
        let ok = put_setting(&app, token, key, seed).await;
        assert_eq_no_content(&ok);
        corrupt_setting_row(&app, key, corrupt_raw).await;
        assert!(
            app.state.system_settings.get(key).await.is_err(),
            "corrupt row must fail normal read: {key}"
        );
        let deleted = app
            .request(
                Method::DELETE,
                &format!("/api/v1/system/settings/{key}"),
                Auth::Bearer(token),
                None,
            )
            .await;
        assert_eq!(
            deleted.status,
            StatusCode::NO_CONTENT,
            "direct delete of corrupt row {key}: {}",
            deleted.text()
        );
        assert!(
            !setting_exists(&app, key).await,
            "corrupt row must be removed: {key}"
        );
    }
}

fn assert_eq_no_content(response: &common::HttpResponse) {
    assert_eq!(
        response.status,
        StatusCode::NO_CONTENT,
        "{}",
        response.text()
    );
}

const ENV_FALLBACK_CHILD: &str = "OMNIPILOT_ENV_FALLBACK_CHILD";

fn clear_env_fallback_vars(command: &mut std::process::Command) {
    for key in [
        "OMNIPILOT_TMDB_API_KEY",
        "OMNIPILOT_TMDB_BEARER_TOKEN",
        "OMNIPILOT_TMDB_BASE_URL",
        "OMNIPILOT_DOUBAN_BASE_URL",
        "OMNIPILOT_TMDB_LANGUAGE",
        "OMNIPILOT_DOUBAN_ENABLED",
        "OMNIPILOT_MUSICBRAINZ_BASE_URL",
        "OMNIPILOT_THEAUDIODB_BASE_URL",
        "OMNIPILOT_THEAUDIODB_API_KEY",
        "OMNIPILOT_ALLOW_PRIVATE_MUSIC_NETWORK",
        "OMNIPILOT_MUSIC_ALLOW_PRIVATE_NETWORK",
    ] {
        command.env_remove(key);
    }
}

#[tokio::test]
async fn invalid_env_fallback_returns_422_without_db_runtime_or_event_changes() {
    if let Ok(case) = std::env::var(ENV_FALLBACK_CHILD) {
        run_invalid_env_fallback_child(&case).await;
        return;
    }
    let exe = std::env::current_exe().expect("current test exe");
    let cases = [
        (
            "scraper_tmdb_base",
            "OMNIPILOT_TMDB_BASE_URL",
            "ftp://invalid.example",
        ),
        (
            "scraper_douban_base",
            "OMNIPILOT_DOUBAN_BASE_URL",
            "ftp://invalid.example",
        ),
        ("scraper_language", "OMNIPILOT_TMDB_LANGUAGE", "bad lang!"),
        ("scraper_douban_flag", "OMNIPILOT_DOUBAN_ENABLED", "maybe"),
    ];
    for (case, env_key, env_value) in cases {
        let mut command = std::process::Command::new(&exe);
        command.args([
            "--exact",
            "invalid_env_fallback_returns_422_without_db_runtime_or_event_changes",
            "--nocapture",
        ]);
        clear_env_fallback_vars(&mut command);
        command
            .env(ENV_FALLBACK_CHILD, case)
            .env(env_key, env_value);
        let output = tokio::task::spawn_blocking(move || command.output())
            .await
            .expect("child task joins")
            .expect("child process runs");
        assert!(
            output.status.success(),
            "case {case} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

async fn raw_setting_value(app: &TestApp, key: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT value FROM system_settings WHERE key = ?")
        .bind(key)
        .fetch_one(app.state.db.pool())
        .await
        .expect("raw setting row")
}

fn assert_no_settings_event(
    events: &mut tokio::sync::broadcast::Receiver<omni_core::Event>,
    key: &str,
) {
    while let Ok(event) = events.try_recv() {
        if event.event_type == omni_core::OmniEvent::SettingsUpdated {
            assert_ne!(
                event.data.get("key").and_then(Value::as_str),
                Some(key),
                "rejected change must not publish settings_updated for {key}"
            );
        }
    }
}

async fn run_invalid_env_fallback_child(case: &str) {
    let app = TestApp::new(&format!("env-fallback-{case}")).await;
    let (admin, _) = app.bootstrap_admin(&format!("env-fallback-{case}")).await;
    let token = admin.access_token.as_str();

    let scraper_cases = [
        (
            "scraper_tmdb_base",
            "tmdb.base_url",
            json!("https://api.themoviedb.org/3"),
        ),
        (
            "scraper_douban_base",
            "douban.base_url",
            json!("https://frodo.douban.com/api/v2"),
        ),
        ("scraper_language", "tmdb.language", json!("en-US")),
        ("scraper_douban_flag", "douban.enabled", json!(true)),
    ];
    if let Some((_, key, baseline)) = scraper_cases.iter().find(|(name, _, _)| *name == case) {
        let ok = put_setting(&app, token, key, baseline.clone()).await;
        assert_eq!(
            ok.status,
            StatusCode::NO_CONTENT,
            "baseline {key}: {}",
            ok.text()
        );
        let raw_before = raw_setting_value(&app, key).await;
        let cached_before = omni_server::get_setting_cached(&app.state, key)
            .await
            .expect("cached setting")
            .expect("value");
        assert_eq!(
            app.state.cache.get(&(*key).to_owned()).await,
            Some(Some(cached_before.clone())),
            "baseline setting must be cached"
        );
        let tmdb_before = app.state.scraper.has_tmdb();
        let douban_before = app.state.scraper.has_douban();
        let http_before = app.state.scraper.http_client();
        let mut events = app.state.events.subscribe();

        let rejected = put_setting(&app, token, key, Value::Null).await;
        assert_eq!(
            rejected.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "PUT null {key}: {}",
            rejected.text()
        );
        assert_eq!(raw_setting_value(&app, key).await, raw_before);
        assert_eq!(
            app.state.cache.get(&(*key).to_owned()).await,
            Some(Some(cached_before.clone())),
            "rejected PUT must not invalidate cache for {key}"
        );
        assert_eq!(app.state.scraper.has_tmdb(), tmdb_before);
        assert_eq!(app.state.scraper.has_douban(), douban_before);
        assert!(http_before.ptr_eq(&app.state.scraper.http_client()));
        assert_no_settings_event(&mut events, key);

        let rejected = app
            .request(
                Method::DELETE,
                &format!("/api/v1/system/settings/{key}"),
                Auth::Bearer(token),
                None,
            )
            .await;
        assert_eq!(
            rejected.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "DELETE {key}: {}",
            rejected.text()
        );
        assert_eq!(raw_setting_value(&app, key).await, raw_before);
        assert_eq!(
            app.state.cache.get(&(*key).to_owned()).await,
            Some(Some(cached_before)),
            "rejected DELETE must not invalidate cache for {key}"
        );
        assert_eq!(app.state.scraper.has_tmdb(), tmdb_before);
        assert_eq!(app.state.scraper.has_douban(), douban_before);
        assert!(http_before.ptr_eq(&app.state.scraper.http_client()));
        assert_no_settings_event(&mut events, key);
        return;
    }

    panic!("unknown env fallback child case {case}");
}
