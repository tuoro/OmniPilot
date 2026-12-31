//! Route A REST 契约、认证安全、设置加密与站点管理集成测试。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use common::{Auth, TestApp, spawn_router};
use serde_json::{Value, json};

fn mock_torrent_item(title: &str, id: u64) -> Value {
    json!({
        "attributes": {
            "name": title,
            "description": "Mock release description",
            "download_link": format!("/dl/{id}.torrent"),
            "details_link": format!("/details/{id}"),
            "size": 2_147_483_648u64,
            "seeders": 42,
            "leechers": 3,
            "completed": 7,
            "created_at": "2024-05-01 12:00:00",
        }
    })
}

#[derive(Clone)]
struct SiteMock {
    search_hits: Arc<AtomicUsize>,
    slow_active: Arc<AtomicUsize>,
}

fn mock_site_router(mock: SiteMock) -> Router {
    Router::new()
        .route("/", get(mock_site_home))
        .route("/api/torrents", get(mock_site_torrents))
        .route("/api/slow", get(mock_site_slow))
        .with_state(mock)
}

async fn mock_site_home() -> &'static str {
    "<html><body>mock tracker home</body></html>"
}

async fn mock_site_torrents(State(mock): State<SiteMock>) -> Json<Value> {
    mock.search_hits.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "data": [
            mock_torrent_item("Fight Club 1999 1080p BluRay x264", 1),
            mock_torrent_item("Fight Club 1999 2160p WEB-DL HDR", 2),
        ]
    }))
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn mock_site_slow(State(mock): State<SiteMock>) -> Json<Value> {
    mock.slow_active.fetch_add(1, Ordering::SeqCst);
    let _guard = ActiveGuard(Arc::clone(&mock.slow_active));
    tokio::time::sleep(Duration::from_secs(60)).await;
    Json(json!({"data": []}))
}

fn site_body(site_addr: std::net::SocketAddr, name: &str, domain: &str) -> Value {
    json!({
        "name": name,
        "domain": domain,
        "url": format!("http://{site_addr}/"),
        "timeout": 5,
        "note": {"schema": "json", "search_path": "/api/torrents?search={keyword}&page={page}"},
    })
}

#[tokio::test]
async fn initialization_login_logout_and_no_query_credentials() {
    let app = TestApp::new("auth-flow").await;

    let info = app
        .request(Method::GET, "/api/v1/system/info", Auth::None, None)
        .await;
    assert_eq!(info.status, StatusCode::OK);
    let body = info.json();
    assert_eq!(body["name"], "OmniPilot");
    assert_eq!(body["initialized"], false);
    assert!(body.get("version").is_some());
    assert!(body.get("data").is_none());

    let init = app
        .request(Method::GET, "/api/v1/auth/initialization", Auth::None, None)
        .await;
    assert_eq!(init.status, StatusCode::OK);
    let body = init.json();
    assert_eq!(body, json!({"initialized": false}));
    assert!(body.get("configured_username").is_none());

    let api_key = "test-api-key-0123456789";
    let created = app.initialize("admin", "password-12345", api_key).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let user = created.json();
    assert_eq!(user["name"], "admin");
    assert_eq!(user["is_superuser"], true);
    assert!(user.get("hashed_password").is_none());
    assert!(user.get("otp_secret").is_none());

    let second = app
        .initialize("other", "password-12345", "other-api-key-0123456789")
        .await;
    assert_eq!(second.status, StatusCode::CONFLICT);
    assert_eq!(second.json()["code"], "already_initialized");

    let login = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": "password-12345"})),
        )
        .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let body = login.json();
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["expires_in"], 3600);
    assert_eq!(body["user"]["name"], "admin");
    assert!(body.get("access_token").is_some());
    assert!(body.get("data").is_none());
    assert!(body.get("level").is_none());
    let set_cookie = login
        .headers
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .expect("set-cookie");
    assert!(set_cookie.contains("omnipilot_resource="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Max-Age=90"));
    let cookie = set_cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_owned())
        .expect("cookie value");
    let token = body["access_token"].as_str().expect("token").to_owned();

    let legacy_login = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": "password-12345", "grant_type": "password"})),
        )
        .await;
    assert_eq!(legacy_login.status, StatusCode::UNPROCESSABLE_ENTITY);

    let wrong = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": "wrong-password"})),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.json()["code"], "unauthorized");

    for auth in [Auth::Bearer(&token), Auth::ApiKey(api_key)] {
        let me = app
            .request(Method::GET, "/api/v1/users/me", auth, None)
            .await;
        assert_eq!(me.status, StatusCode::OK, "{}", me.text());
        assert_eq!(me.json()["name"], "admin");
    }

    // 资源 Cookie 只能用于只读资源 / SSE，不得认证普通 JSON API。
    let cookie_me = app
        .request(Method::GET, "/api/v1/users/me", Auth::Cookie(&cookie), None)
        .await;
    assert_eq!(
        cookie_me.status,
        StatusCode::UNAUTHORIZED,
        "resource cookie must not authenticate AuthUser endpoints"
    );

    for path in [
        format!("/api/v1/users/me?token={token}"),
        format!("/api/v1/users/me?apikey={api_key}"),
        "/api/v1/system/global?token=legacy-query-token".to_owned(),
    ] {
        let response = app.request(Method::GET, &path, Auth::None, None).await;
        assert_ne!(
            response.status,
            StatusCode::OK,
            "query credential must fail: {path}"
        );
        assert!(response.json().get("success").is_none());
    }
    let global = app
        .request(
            Method::GET,
            "/api/v1/system/global?token=legacy-query-token",
            Auth::None,
            None,
        )
        .await;
    assert_eq!(global.status, StatusCode::NOT_FOUND);
    assert_eq!(global.json()["code"], "route_not_found");

    let logout = app
        .request(Method::POST, "/api/v1/auth/logout", Auth::None, None)
        .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    assert!(logout.bytes.is_empty());
    let cleared = logout
        .headers
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .expect("clear cookie");
    assert!(cleared.contains("Max-Age=0"));

    let initialized = app
        .request(Method::GET, "/api/v1/auth/initialization", Auth::None, None)
        .await
        .json();
    assert_eq!(initialized, json!({"initialized": true}));

    let info = app
        .request(Method::GET, "/api/v1/system/info", Auth::None, None)
        .await
        .json();
    assert_eq!(info["initialized"], true);
}

#[tokio::test]
async fn health_and_fallback_errors_share_the_json_contract() {
    let app = TestApp::new("fallback").await;
    let live = app
        .request(Method::GET, "/health/live", Auth::None, None)
        .await;
    assert_eq!(live.status, StatusCode::OK);
    assert_eq!(live.json(), json!({"status": "ok"}));
    let ready = app
        .request(Method::GET, "/health/ready", Auth::None, None)
        .await;
    assert_eq!(ready.status, StatusCode::OK);
    assert_eq!(ready.json(), json!({"status": "ready"}));

    let missing = app
        .request(Method::GET, "/api/v1/does-not-exist", Auth::None, None)
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let body = missing.json();
    assert_eq!(body["code"], "route_not_found");
    assert!(body["message"].is_string());
    assert!(body.get("success").is_none());
    assert!(body.get("data").is_none());

    let method = app
        .request(Method::POST, "/api/v1/users/me", Auth::None, None)
        .await;
    assert_eq!(method.status, StatusCode::METHOD_NOT_ALLOWED);
    let body = method.json();
    assert_eq!(body["code"], "method_not_allowed");
    assert!(body.get("success").is_none());
}

#[tokio::test]
async fn sensitive_settings_are_redacted_encrypted_and_superuser_only() {
    let app = TestApp::new("settings").await;
    let (admin, _api_key) = app.bootstrap_admin("settings").await;

    let put = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/tmdb.api_key",
            Auth::Bearer(&admin.access_token),
            Some(&json!("tmdb-secret-value")),
        )
        .await;
    assert_eq!(put.status, StatusCode::NO_CONTENT, "{}", put.text());
    assert!(put.bytes.is_empty());

    let get = app
        .request(
            Method::GET,
            "/api/v1/system/settings/tmdb.api_key",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(get.status, StatusCode::OK);
    let body = get.json();
    assert_eq!(body["key"], "tmdb.api_key");
    assert_eq!(body["sensitive"], true);
    assert_eq!(body["configured"], true);
    assert_eq!(body["value"], "[REDACTED]");
    assert!(!body.to_string().contains("tmdb-secret-value"));

    let raw: String =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.api_key'")
            .fetch_one(app.state.db.pool())
            .await
            .expect("raw setting");
    assert!(raw.starts_with("enc:v1:"));
    assert!(!raw.contains("tmdb-secret-value"));

    let language = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/tmdb.language",
            Auth::Bearer(&admin.access_token),
            Some(&json!("en-US")),
        )
        .await;
    assert_eq!(language.status, StatusCode::NO_CONTENT);
    let get = app
        .request(
            Method::GET,
            "/api/v1/system/settings/tmdb.language",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(get["value"], "en-US");
    assert_eq!(get["sensitive"], false);

    let short_token = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/auth.api_token",
            Auth::Bearer(&admin.access_token),
            Some(&json!("too-short")),
        )
        .await;
    assert_eq!(short_token.status, StatusCode::UNPROCESSABLE_ENTITY);
    let long_token = "long-api-token-value-123456";
    let put_token = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/auth.api_token",
            Auth::Bearer(&admin.access_token),
            Some(&json!(long_token)),
        )
        .await;
    assert_eq!(put_token.status, StatusCode::NO_CONTENT);
    let get_token = app
        .request(
            Method::GET,
            "/api/v1/system/settings/auth.api_token",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(get_token["value"], "[REDACTED]");
    assert!(!get_token.to_string().contains(long_token));
    let raw_token: String =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'auth.api_token'")
            .fetch_one(app.state.db.pool())
            .await
            .expect("raw token");
    assert!(raw_token.starts_with("enc:v1:"));
    assert!(!raw_token.contains(long_token));

    let non_string = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/tmdb.api_key",
            Auth::Bearer(&admin.access_token),
            Some(&json!(123)),
        )
        .await;
    assert_eq!(non_string.status, StatusCode::UNPROCESSABLE_ENTITY);

    let delete = app
        .request(
            Method::DELETE,
            "/api/v1/system/settings/tmdb.language",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete.status, StatusCode::NO_CONTENT);
    let missing = app
        .request(
            Method::GET,
            "/api/v1/system/settings/tmdb.language",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let delete_again = app
        .request(
            Method::DELETE,
            "/api/v1/system/settings/tmdb.language",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete_again.status, StatusCode::NO_CONTENT);

    let create = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "alice", "password": "alice-password-123"})),
        )
        .await;
    assert_eq!(create.status, StatusCode::CREATED);
    let alice = app.login("alice", "alice-password-123").await;
    for method in [Method::GET, Method::PUT, Method::DELETE] {
        let body = if method == Method::PUT {
            Some(json!("blocked"))
        } else {
            None
        };
        let response = app
            .request(
                method,
                "/api/v1/system/settings/tmdb.api_key",
                Auth::Bearer(&alice.access_token),
                body.as_ref(),
            )
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
        assert_eq!(response.json()["code"], "forbidden");
    }
}

#[tokio::test]
async fn users_crud_pagination_and_rest_statuses() {
    let app = TestApp::new("users").await;
    let (admin, _) = app.bootstrap_admin("users").await;
    for index in 0..24 {
        let response = app
            .request(
                Method::POST,
                "/api/v1/users",
                Auth::Bearer(&admin.access_token),
                Some(&json!({"name": format!("user-{index:02}"), "email": format!("u{index}@example.com"), "password": "user-pass-12345678"})),
            )
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
        assert_eq!(response.json()["name"], format!("user-{index:02}"));
    }

    let page = app
        .request(
            Method::GET,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    let body = page.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 20);
    assert_eq!(body["total"], 25);
    assert_eq!(body["items"].as_array().expect("items").len(), 20);
    assert!(page.headers.get("x-page-size").is_none());

    let page2 = app
        .request(
            Method::GET,
            "/api/v1/users?page=2&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(page2["items"].as_array().expect("items").len(), 5);
    assert_eq!(page2["page"], 2);

    for path in [
        "/api/v1/users?page=0",
        "/api/v1/users?page_size=201",
        "/api/v1/users?count=10",
    ] {
        let response = app
            .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    }

    let first_id = body["items"]
        .as_array()
        .expect("page items")
        .iter()
        .find(|item| item["name"] == "user-00")
        .and_then(|item| item["id"].as_i64())
        .expect("user-00 on page 1");
    let fetched = app
        .request(
            Method::GET,
            &format!("/api/v1/users/{first_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(fetched.status, StatusCode::OK);
    assert_eq!(fetched.json()["name"], "user-00");

    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/users/{first_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "renamed-user", "email": null})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    let body = patched.json();
    assert_eq!(body["name"], "renamed-user");
    assert_eq!(body["email"], Value::Null);
    assert!(body.get("settings").is_none());
    assert!(body.get("permissions").is_none());

    for (method, path, payload) in [
        (
            Method::POST,
            "/api/v1/users".to_owned(),
            json!({"name": "dead-write", "otp_secret": "SECRETOTP"}),
        ),
        (
            Method::POST,
            "/api/v1/users".to_owned(),
            json!({"name": "dead-write", "permissions": {"admin": true}}),
        ),
        (
            Method::POST,
            "/api/v1/users".to_owned(),
            json!({"name": "dead-write", "settings": {"theme": "dark"}}),
        ),
        (
            Method::PATCH,
            format!("/api/v1/users/{first_id}"),
            json!({"otp_secret": "SECRETOTP"}),
        ),
        (
            Method::PATCH,
            format!("/api/v1/users/{first_id}"),
            json!({"permissions": {}}),
        ),
        (
            Method::PATCH,
            format!("/api/v1/users/{first_id}"),
            json!({"settings": {"theme": "dark"}}),
        ),
    ] {
        let response = app
            .request(
                method,
                &path,
                Auth::Bearer(&admin.access_token),
                Some(&payload),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} {payload}"
        );
    }

    let duplicate = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "renamed-user"})),
        )
        .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);
    assert_eq!(duplicate.json()["code"], "user_name_conflict");

    let normal = app.login("user-01", "user-pass-12345678").await;
    assert!(normal.user["is_superuser"].as_bool().is_some());
    let forbidden = app
        .request(
            Method::GET,
            "/api/v1/users",
            Auth::Bearer(&normal.access_token),
            None,
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    let me = app
        .request(
            Method::GET,
            "/api/v1/users/me",
            Auth::Bearer(&normal.access_token),
            None,
        )
        .await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.json()["name"], "user-01");

    let delete_last = app
        .request(
            Method::DELETE,
            &format!(
                "/api/v1/users/{}",
                admin.user["id"].as_i64().expect("admin id")
            ),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete_last.status, StatusCode::CONFLICT);
    assert_eq!(delete_last.json()["code"], "last_active_superuser");

    let second_admin = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "admin-two", "is_superuser": true})),
        )
        .await;
    assert_eq!(second_admin.status, StatusCode::CREATED);
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/users/{first_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(deleted.bytes.is_empty());
    let missing = app
        .request(
            Method::DELETE,
            &format!("/api/v1/users/{first_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sites_crud_priorities_cookie_encryption_and_projection() {
    let mock = SiteMock {
        search_hits: Arc::new(AtomicUsize::new(0)),
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock.clone())).await;
    let app = TestApp::new("sites").await;
    let (admin, _) = app.bootstrap_admin("sites").await;

    let mut create_body = site_body(site_addr, "MockSite", "Mock.Example.COM");
    create_body["cookie"] = json!("site-cookie-secret");
    create_body["apikey"] = json!("site-apikey-secret");
    let created = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&create_body),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let site = created.json();
    let site_id = site["id"].as_i64().expect("site id");
    assert_eq!(site["domain"], "mock.example.com");
    assert_eq!(site["priority"], 1);
    assert!(site["updated_at"].as_i64().expect("updated_at") > 1_600_000_000);
    assert_eq!(site["cookie"], "[REDACTED]");
    assert_eq!(site["apikey"], "[REDACTED]");
    for removed in [
        "pri",
        "proxy",
        "render",
        "public",
        "downloader",
        "lst_mod_date",
    ] {
        assert!(
            site.get(removed).is_none(),
            "removed field {removed} leaked"
        );
    }

    let raw_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_one(app.state.db.pool())
        .await
        .expect("raw cookie");
    assert!(raw_cookie.starts_with("enc:v1:"));
    assert!(!raw_cookie.contains("site-cookie-secret"));

    let list = app
        .request(
            Method::GET,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(list["page"], 1);
    assert_eq!(list["page_size"], 20);
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["cookie"], "[REDACTED]");

    let create_user = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "viewer", "password": "viewer-password-123"})),
        )
        .await;
    assert_eq!(create_user.status, StatusCode::CREATED);
    let viewer = app.login("viewer", "viewer-password-123").await;
    let projection = app
        .request(
            Method::GET,
            "/api/v1/sites",
            Auth::Bearer(&viewer.access_token),
            None,
        )
        .await
        .json();
    let option = &projection["items"][0];
    assert_eq!(option["id"], site_id);
    assert_eq!(option["name"], "MockSite");
    assert_eq!(option["is_active"], true);
    assert!(option.get("cookie").is_none());
    assert!(option.get("note").is_none());
    assert_eq!(projection["page_size"], 20);

    sqlx::query("UPDATE sites SET updated_at = 1 WHERE id = ?")
        .bind(site_id)
        .execute(app.state.db.pool())
        .await
        .expect("reset updated_at");
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"priority": 7, "cookie": null})),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    let patched = patched.json();
    assert_eq!(patched["priority"], 7);
    assert_eq!(patched["cookie"], Value::Null);
    assert!(patched["updated_at"].as_i64().expect("timestamp") > 1);

    let priorities = app
        .request(
            Method::PUT,
            "/api/v1/sites/priorities",
            Auth::Bearer(&admin.access_token),
            Some(&json!([{"id": site_id, "priority": 3}])),
        )
        .await;
    assert_eq!(priorities.status, StatusCode::NO_CONTENT);
    assert!(priorities.bytes.is_empty());
    let site = app
        .request(
            Method::GET,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(site["priority"], 3);

    let set_cookie = app
        .request(
            Method::PUT,
            &format!("/api/v1/sites/{site_id}/cookie"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"cookie": "new-cookie-secret", "ua": "UA/2"})),
        )
        .await;
    assert_eq!(set_cookie.status, StatusCode::NO_CONTENT);
    let raw_cookie: String = sqlx::query_scalar("SELECT cookie FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_one(app.state.db.pool())
        .await
        .expect("raw cookie");
    assert!(raw_cookie.starts_with("enc:v1:"));
    assert!(!raw_cookie.contains("new-cookie-secret"));

    let old_field = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "Old",
                "domain": "old.example.com",
                "url": "https://old.example.com",
                "pri": 1
            })),
        )
        .await;
    assert_eq!(old_field.status, StatusCode::UNPROCESSABLE_ENTITY);

    let duplicate = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&site_body(site_addr, "Dup", "mock.example.com")),
        )
        .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);
    assert_eq!(duplicate.json()["code"], "site_domain_conflict");

    let forbidden = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&viewer.access_token),
            Some(&site_body(site_addr, "Viewer", "viewer.example.com")),
        )
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);

    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let missing = app
        .request(
            Method::GET,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let missing_delete = app
        .request(
            Method::DELETE,
            &format!("/api/v1/sites/{site_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing_delete.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn site_test_resources_and_statistics_contract() {
    let mock = SiteMock {
        search_hits: Arc::new(AtomicUsize::new(0)),
        slow_active: Arc::new(AtomicUsize::new(0)),
    };
    let site_addr = spawn_router(mock_site_router(mock.clone())).await;
    let app = TestApp::new("site-resources").await;
    let (admin, _) = app.bootstrap_admin("site-resources").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&admin.access_token),
            Some(&site_body(site_addr, "MockSite", "mock.example.com")),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let site_id = created.json()["id"].as_i64().expect("site id");

    let tested = app
        .request(
            Method::POST,
            &format!("/api/v1/sites/{site_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(tested.status, StatusCode::OK, "{}", tested.text());
    let body = tested.json();
    assert_eq!(body["ok"], true);
    assert_eq!(body["status_code"], 200);
    assert!(body["elapsed_ms"].is_u64());
    assert!(body["message"].is_string());
    assert!(body.get("success").is_none());

    let resources = app
        .request(
            Method::GET,
            &format!(
                "/api/v1/sites/{site_id}/resources?keyword=Fight&page=1&page_size=1&media_type=电影"
            ),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(resources.status, StatusCode::OK, "{}", resources.text());
    let body = resources.json();
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 1);
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);
    let torrent = &body["items"][0];
    assert!(torrent.get("site_priority").is_some());
    assert!(torrent.get("upload_factor").is_some());
    assert!(torrent.get("download_factor").is_some());
    assert!(torrent.get("category").is_some());
    for removed in [
        "date_elapsed",
        "freedate",
        "freedate_diff",
        "pri_order",
        "site_order",
        "volume_factor",
        "site_proxy",
        "site_downloader",
    ] {
        assert!(
            torrent.get(removed).is_none(),
            "removed field {removed} leaked"
        );
    }

    let bad_type = app
        .request(
            Method::GET,
            &format!("/api/v1/sites/{site_id}/resources?media_type=invalid"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(bad_type.status, StatusCode::UNPROCESSABLE_ENTITY);

    let stats = app
        .request(
            Method::GET,
            "/api/v1/sites/statistics",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(stats.status, StatusCode::OK, "{}", stats.text());
    let stats = stats.json();
    assert_eq!(stats["page"], 1);
    assert_eq!(stats["page_size"], 20);
    assert!(stats["total"].as_u64().expect("total") >= 1);
    let record = &stats["items"][0];
    assert_eq!(record["domain"], "mock.example.com");
    assert!(record.get("last_state").is_some());
    assert!(record["updated_at"].is_i64());
    assert!(record.get("lst_state").is_none());
    assert!(record.get("lst_mod_date").is_none());

    let one = app
        .request(
            Method::GET,
            "/api/v1/sites/statistics/mock.example.com",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(one.status, StatusCode::OK);
    assert_eq!(one.json()["domain"], "mock.example.com");
    let missing = app
        .request(
            Method::GET,
            "/api/v1/sites/statistics/missing.example.com",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn otp_enabled_user_cannot_login_without_second_factor() {
    let app = TestApp::new("mfa-fail-closed").await;
    let api_key = "test-api-key-0123456789";
    let created = app.initialize("admin", "password-12345", api_key).await;
    assert_eq!(created.status, StatusCode::CREATED);
    sqlx::query("UPDATE users SET is_otp = 1 WHERE name = 'admin'")
        .execute(app.state.db.pool())
        .await
        .expect("enable otp flag");

    let response = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": "password-12345"})),
        )
        .await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    let body = response.json();
    assert_eq!(body["code"], "mfa_required");
    assert_eq!(
        body["message"],
        "账号已启用二次验证，当前版本暂不支持 OTP 登录"
    );
    assert!(body.get("access_token").is_none());
    assert!(response.headers.get("set-cookie").is_none());

    let wrong = app
        .request(
            Method::POST,
            "/api/v1/auth/login",
            Auth::None,
            Some(&json!({"username": "admin", "password": "wrong-password"})),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED, "{}", wrong.text());
    assert_eq!(wrong.json()["code"], "unauthorized");
}

#[tokio::test]
async fn custom_settings_default_encrypted_and_keys_are_canonical() {
    let app = TestApp::new("custom-settings").await;
    let (admin, _api_key) = app.bootstrap_admin("custom-settings").await;

    for key in [
        "TMDB.API_KEY",
        "Auth.Api_Token",
        "tmdb-api-key",
        "custom..secret",
        "custom.Secret",
    ] {
        let response = app
            .request(
                Method::PUT,
                &format!("/api/v1/system/settings/{key}"),
                Auth::Bearer(&admin.access_token),
                Some(&json!("must-be-rejected")),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{key} must be rejected as non-canonical"
        );
    }

    let custom_secret = "custom-secret-value-not-in-allowlist";
    let put = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/custom.secret",
            Auth::Bearer(&admin.access_token),
            Some(&json!(custom_secret)),
        )
        .await;
    assert_eq!(put.status, StatusCode::NO_CONTENT, "{}", put.text());
    let raw: String =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'custom.secret'")
            .fetch_one(app.state.db.pool())
            .await
            .expect("raw custom setting");
    assert!(raw.starts_with("enc:v1:"));
    assert!(!raw.contains(custom_secret));
    let get = app
        .request(
            Method::GET,
            "/api/v1/system/settings/custom.secret",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await
        .json();
    assert_eq!(get["sensitive"], true);
    assert_eq!(get["configured"], true);
    assert_eq!(get["value"], "[REDACTED]");
    assert!(!get.to_string().contains(custom_secret));

    let public = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/tmdb.language",
            Auth::Bearer(&admin.access_token),
            Some(&json!("zh-CN")),
        )
        .await;
    assert_eq!(public.status, StatusCode::NO_CONTENT);
    let raw_public: String =
        sqlx::query_scalar("SELECT value FROM system_settings WHERE key = 'tmdb.language'")
            .fetch_one(app.state.db.pool())
            .await
            .expect("raw public setting");
    assert!(!raw_public.starts_with("enc:v1:"));
    assert_eq!(raw_public, "\"zh-CN\"");
}

#[tokio::test]
async fn no_argument_endpoints_reject_any_query_parameter() {
    let app = TestApp::new("empty-query").await;
    let (admin, _) = app.bootstrap_admin("empty-query").await;
    let paths = [
        ("/api/v1/system/info?token=anything".to_owned(), false),
        ("/api/v1/system/info?foo=bar".to_owned(), false),
        ("/health/live?token=anything".to_owned(), false),
        ("/health/live?foo=bar".to_owned(), false),
        ("/health/ready?foo=bar".to_owned(), false),
        ("/api/v1/auth/initialization?foo=bar".to_owned(), false),
        ("/api/v1/users/me?token=anything".to_owned(), true),
        ("/api/v1/users/me?foo=bar".to_owned(), true),
        (
            "/api/v1/search/last/context?token=anything".to_owned(),
            true,
        ),
        ("/api/v1/search/last/context?foo=bar".to_owned(), true),
        ("/api/v1/sites/999999?foo=bar".to_owned(), true),
        ("/api/v1/sites/999999?token=anything".to_owned(), true),
        (
            "/api/v1/system/settings/tmdb.language?foo=bar".to_owned(),
            true,
        ),
        ("/api/v1/users/1?foo=bar".to_owned(), true),
    ];
    for (path, authenticated) in paths {
        let auth = if authenticated {
            Auth::Bearer(&admin.access_token)
        } else {
            Auth::None
        };
        let response = app.request(Method::GET, &path, auth, None).await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "no-argument endpoint must reject query: {path}: {}",
            response.text()
        );
    }
    let logout = app
        .request(
            Method::POST,
            "/api/v1/auth/logout?foo=bar",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(logout.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn login_create_user_and_season_detail_reject_query_parameters() {
    let app = TestApp::new("empty-query-extra").await;
    let (admin, _) = app.bootstrap_admin("empty-query-extra").await;
    let login = app
        .request(
            Method::POST,
            "/api/v1/auth/login?foo=bar",
            Auth::None,
            Some(&json!({"username": "admin", "password": "not-the-password"})),
        )
        .await;
    assert_eq!(login.status, StatusCode::UNPROCESSABLE_ENTITY);
    let create_user = app
        .request(
            Method::POST,
            "/api/v1/users?foo=bar",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "query-should-not-create"})),
        )
        .await;
    assert_eq!(create_user.status, StatusCode::UNPROCESSABLE_ENTITY);
    let season_detail = app
        .request(
            Method::GET,
            "/api/v1/media/tmdb/550/seasons/1?foo=bar",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(season_detail.status, StatusCode::UNPROCESSABLE_ENTITY);
}
