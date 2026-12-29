//! Phase 1 HTTP API 端到端集成测试。
//!
//! 测试通过真实 TCP 监听与 HTTP/1.1 请求覆盖路由、鉴权优先级、Cookie、分页头、
//! 用户 CRUD、系统配置、事件总线与健康检查。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mp_core::AppConfig;
use mp_server::{AppState, build_app, init_state};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const ADMIN_PASSWORD: &str = "admin-pass-123";
const ADMIN_API_KEY: &str = "api-key-1234567890";
const ALICE_PASSWORD: &str = "alice-pass-123";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn temp_dir(label: &str) -> TempDir {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "omnipilot-http-{}-{label}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("test temp dir is created");
    TempDir { path }
}

struct TestServer {
    addr: std::net::SocketAddr,
    state: AppState,
    shutdown: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
    _dir: TempDir,
}

impl TestServer {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with_api_token(api_token: Option<&str>) -> Self {
        Self::start_with(|config| {
            config.api_token = api_token.map(str::to_owned);
        })
        .await
    }

    async fn start_with<F>(configure: F) -> Self
    where
        F: FnOnce(&mut AppConfig),
    {
        let dir = temp_dir("server");
        let mut config = AppConfig {
            data_dir: dir.path().to_path_buf(),
            host: "127.0.0.1".to_owned(),
            port: 0,
            ..AppConfig::default()
        };
        configure(&mut config);
        let state = init_state(config).await.expect("state initializes");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener binds");
        let addr = listener.local_addr().expect("local addr is available");
        let app = build_app(state.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        Self {
            addr,
            state,
            shutdown: Some(shutdown_tx),
            handle,
            _dir: dir,
        }
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = self.handle.await;
        self.state.db.close().await;
    }
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    headers: HashMap<String, Vec<String>>,
    body: String,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("body is not JSON ({error}): {}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .and_then(|values| values.first())
            .map(String::as_str)
    }
}

fn h(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

async fn send(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> HttpResponse {
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }

    let mut stream = TcpStream::connect(addr)
        .await
        .expect("test client connects");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("request is written");
    stream.flush().await.expect("request is flushed");
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut raw))
        .await
        .expect("response arrives before timeout")
        .expect("response is read");
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> HttpResponse {
    let raw = std::str::from_utf8(raw).expect("response is UTF-8");
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .expect("response has header separator");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line exists");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code exists")
        .parse::<u16>()
        .expect("status code is numeric");
    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers
                .entry(name.trim().to_ascii_lowercase())
                .or_default()
                .push(value.trim().to_owned());
        }
    }
    let chunked = headers.get("transfer-encoding").is_some_and(|values| {
        values
            .iter()
            .any(|value| value.eq_ignore_ascii_case("chunked"))
    });
    let body = if chunked {
        decode_chunked(body)
    } else {
        body.to_owned()
    };
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn decode_chunked(mut data: &str) -> String {
    let mut output = String::new();
    loop {
        let (size_line, rest) = data
            .split_once("\r\n")
            .expect("chunk size line has terminator");
        let size_text = size_line.split(';').next().unwrap_or(size_line).trim();
        let size = usize::from_str_radix(size_text, 16).expect("chunk size is hex");
        if size == 0 {
            break;
        }
        output.push_str(&rest[..size]);
        data = &rest[size + 2..];
    }
    output
}

async fn send_json(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    let mut headers = vec![h("Content-Type", "application/json")];
    if let Some(token) = bearer {
        headers.push(h("Authorization", &format!("Bearer {token}")));
    }
    send(addr, method, path, &headers, body).await
}

async fn initialize(
    server: &TestServer,
    username: &str,
    password: &str,
    api_key: &str,
) -> HttpResponse {
    let body = json!({
        "username": username,
        "password": password,
        "confirm_password": password,
        "api_key": api_key,
    })
    .to_string();
    send_json(
        server.addr,
        "POST",
        "/api/v1/login/initialization",
        None,
        Some(&body),
    )
    .await
}

async fn login(server: &TestServer, username: &str, password: &str) -> HttpResponse {
    let body = format!("username={username}&password={password}&grant_type=password");
    send(
        server.addr,
        "POST",
        "/api/v1/login/access-token",
        &[h("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
    )
    .await
}

async fn login_and_token(server: &TestServer, username: &str, password: &str) -> String {
    let response = login(server, username, password).await;
    assert_eq!(response.status, 200, "login failed: {}", response.body);
    response.json()["access_token"]
        .as_str()
        .expect("access_token is a string")
        .to_owned()
}

async fn initialize_admin(server: &TestServer) {
    let response = initialize(server, "admin", ADMIN_PASSWORD, ADMIN_API_KEY).await;
    assert_eq!(response.status, 200, "init failed: {}", response.body);
}

fn assert_unauthorized(response: &HttpResponse) {
    assert_eq!(response.status, 401, "body: {}", response.body);
    assert_eq!(response.header("www-authenticate"), Some("Bearer"));
    let body = response.json();
    assert_eq!(body["success"], false);
}

fn assert_success_body(body: &Value) {
    assert_eq!(body["success"], true);
    assert_eq!(body["message"], "");
    assert!(body.get("data").is_some());
}

#[tokio::test]
async fn custom_api_prefix_mounts_routes_without_moving_health() {
    let server = TestServer::start_with(|config| {
        config.api_prefix = "/api/v2/".to_owned();
    })
    .await;

    let default_prefix = send(
        server.addr,
        "GET",
        "/api/v1/login/initialization",
        &[],
        None,
    )
    .await;
    assert_eq!(default_prefix.status, 404);

    let custom_prefix = send(
        server.addr,
        "GET",
        "/api/v2/login/initialization",
        &[],
        None,
    )
    .await;
    assert_eq!(custom_prefix.status, 200, "body: {}", custom_prefix.body);
    assert_eq!(custom_prefix.json()["data"]["initialized"], false);

    let live = send(server.addr, "GET", "/health/live", &[], None).await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json(), json!({"status": "ok"}));

    server.stop().await;
}

#[tokio::test]
async fn health_and_initialization_flow() {
    let server = TestServer::start().await;

    let live = send(server.addr, "GET", "/health/live", &[], None).await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json(), json!({"status": "ok"}));

    let ready = send(server.addr, "GET", "/health/ready", &[], None).await;
    assert_eq!(ready.status, 200);
    assert_eq!(ready.json(), json!({"status": "ok"}));

    let status = send(
        server.addr,
        "GET",
        "/api/v1/login/initialization",
        &[],
        None,
    )
    .await;
    assert_eq!(status.status, 200);
    let body = status.json();
    assert_eq!(body["success"], true);
    assert_eq!(body["message"], "");
    assert_eq!(
        body["data"],
        json!({"initialized": false, "configured_username": null})
    );

    let short_key = initialize(&server, "admin", ADMIN_PASSWORD, "short-key").await;
    assert_eq!(short_key.status, 422, "body: {}", short_key.body);
    assert_eq!(short_key.json()["success"], false);

    let mismatch_body = json!({
        "username": "admin",
        "password": ADMIN_PASSWORD,
        "confirm_password": "different-pass",
        "api_key": ADMIN_API_KEY,
    })
    .to_string();
    let mismatch = send_json(
        server.addr,
        "POST",
        "/api/v1/login/initialization",
        None,
        Some(&mismatch_body),
    )
    .await;
    assert_eq!(mismatch.status, 400, "body: {}", mismatch.body);

    let still_uninitialized = send(
        server.addr,
        "GET",
        "/api/v1/login/initialization",
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(still_uninitialized["data"]["initialized"], false);

    let initialized = initialize(&server, "admin", ADMIN_PASSWORD, ADMIN_API_KEY).await;
    assert_eq!(initialized.status, 200, "body: {}", initialized.body);
    assert_eq!(
        initialized.json(),
        json!({"success": true, "message": "", "data": null})
    );

    let after = send(
        server.addr,
        "GET",
        "/api/v1/login/initialization",
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(
        after["data"],
        json!({"initialized": true, "configured_username": null})
    );

    let second = initialize(
        &server,
        "another",
        "another-pass-123",
        "another-api-key-123",
    )
    .await;
    assert_eq!(second.status, 409, "body: {}", second.body);
    assert_eq!(second.json()["success"], false);

    server.stop().await;
}

#[tokio::test]
async fn login_jwt_cookie_and_auth_priority() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;

    let wrong_password = login(&server, "admin", "wrong-password").await;
    assert_unauthorized(&wrong_password);

    let login_response = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_eq!(login_response.status, 200, "body: {}", login_response.body);
    let token_body = login_response.json();
    assert!(
        token_body.get("success").is_none(),
        "login must be raw Token JSON"
    );
    let access_token = token_body["access_token"]
        .as_str()
        .expect("access_token is a string")
        .to_owned();
    assert!(!access_token.is_empty());
    assert_eq!(token_body["token_type"], "bearer");
    assert_eq!(token_body["super_user"], true);
    assert_eq!(token_body["user_name"], "admin");
    assert_eq!(token_body["level"], 1);
    assert_eq!(token_body["permissions"], json!({}));

    let set_cookie = login_response
        .header("set-cookie")
        .expect("login sets resource cookie");
    assert!(set_cookie.starts_with("MoviePilot="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
    let resource_cookie_token = set_cookie
        .split(';')
        .next()
        .expect("cookie pair exists")
        .strip_prefix("MoviePilot=")
        .expect("cookie name is MoviePilot")
        .to_owned();

    let current = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&access_token),
        None,
    )
    .await;
    assert_eq!(current.status, 200, "body: {}", current.body);
    let current_body = current.json();
    assert_success_body(&current_body);
    assert_eq!(current_body["data"]["name"], "admin");
    assert_eq!(current_body["data"]["is_superuser"], true);
    assert!(current_body["data"].get("hashed_password").is_none());
    assert!(current_body["data"].get("otp_secret").is_none());

    let cookie_only = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("Cookie", &format!("MoviePilot={resource_cookie_token}"))],
        None,
    )
    .await;
    assert_unauthorized(&cookie_only);

    let invalid_jwt_with_api_key = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", "Bearer not-a-valid-jwt"),
            h("X-API-KEY", ADMIN_API_KEY),
        ],
        None,
    )
    .await;
    assert_unauthorized(&invalid_jwt_with_api_key);

    let resource_token_as_bearer_with_api_key = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {resource_cookie_token}")),
            h("X-API-KEY", ADMIN_API_KEY),
        ],
        None,
    )
    .await;
    assert_unauthorized(&resource_token_as_bearer_with_api_key);

    let non_bearer_with_api_key = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", "Basic abc"),
            h("X-API-KEY", ADMIN_API_KEY),
        ],
        None,
    )
    .await;
    assert_unauthorized(&non_bearer_with_api_key);

    let header_api_key = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", ADMIN_API_KEY)],
        None,
    )
    .await;
    assert_eq!(header_api_key.status, 200, "body: {}", header_api_key.body);
    assert_eq!(header_api_key.json()["data"]["name"], "admin");

    let query_apikey = send(
        server.addr,
        "GET",
        &format!("/api/v1/user/current?apikey={ADMIN_API_KEY}"),
        &[],
        None,
    )
    .await;
    assert_eq!(query_apikey.status, 200, "body: {}", query_apikey.body);

    let query_token = send(
        server.addr,
        "GET",
        &format!("/api/v1/user/current?token={ADMIN_API_KEY}"),
        &[],
        None,
    )
    .await;
    assert_eq!(query_token.status, 200, "body: {}", query_token.body);

    let invalid_api_key = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", "wrong-api-key-123456")],
        None,
    )
    .await;
    assert_unauthorized(&invalid_api_key);

    let invalid_apikey_with_token = send(
        server.addr,
        "GET",
        &format!("/api/v1/user/current?apikey=wrong-{ADMIN_API_KEY}"),
        &[],
        None,
    )
    .await;
    assert_unauthorized(&invalid_apikey_with_token);

    let no_credentials = send(server.addr, "GET", "/api/v1/user/current", &[], None).await;
    assert_unauthorized(&no_credentials);

    server.stop().await;
}

#[tokio::test]
async fn normal_user_is_forbidden_from_admin_endpoints() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let create_body = json!({
        "name": "alice",
        "email": "alice@example.com",
        "password": ALICE_PASSWORD,
        "is_active": true,
        "is_superuser": false,
        "permissions": {"search": true},
        "settings": {},
    })
    .to_string();
    let created = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&create_body),
    )
    .await;
    assert_eq!(created.status, 200, "body: {}", created.body);
    assert_eq!(created.json()["success"], true);

    let duplicate = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&create_body),
    )
    .await;
    assert_eq!(duplicate.status, 409, "body: {}", duplicate.body);

    let alice_token = login_and_token(&server, "alice", ALICE_PASSWORD).await;

    let current = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(current.status, 200, "body: {}", current.body);
    assert_eq!(current.json()["data"]["name"], "alice");
    assert_eq!(current.json()["data"]["is_superuser"], false);

    let list = send_json(
        server.addr,
        "GET",
        "/api/v1/user/",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(list.status, 403, "body: {}", list.body);
    assert_eq!(list.json()["success"], false);

    let create_forbidden = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&alice_token),
        Some(&create_body),
    )
    .await;
    assert_eq!(create_forbidden.status, 403);

    let update_forbidden = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&alice_token),
        Some(
            &json!({
                "id": 1,
                "name": "alice",
                "is_active": true,
                "is_superuser": true,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(update_forbidden.status, 403);

    let delete_forbidden = send_json(
        server.addr,
        "DELETE",
        "/api/v1/user/id/1",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(delete_forbidden.status, 403);

    let setting_read_forbidden = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/SITE_NAME",
        Some(&alice_token),
        None,
    )
    .await;
    assert_eq!(setting_read_forbidden.status, 403);

    let setting_write_forbidden = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/SITE_NAME",
        Some(&alice_token),
        Some("\"OmniPilot\""),
    )
    .await;
    assert_eq!(setting_write_forbidden.status, 403);

    server.stop().await;
}

#[tokio::test]
async fn pagination_headers_and_user_crud() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    for name in ["alice", "bob", "carol"] {
        let body = json!({
            "name": name,
            "email": format!("{name}@example.com"),
            "password": ALICE_PASSWORD,
            "is_active": true,
            "is_superuser": false,
        })
        .to_string();
        let response = send_json(
            server.addr,
            "POST",
            "/api/v1/user/",
            Some(&admin_token),
            Some(&body),
        )
        .await;
        assert_eq!(
            response.status, 200,
            "create {name} failed: {}",
            response.body
        );
    }

    let full = send_json(
        server.addr,
        "GET",
        "/api/v1/user/",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(full.status, 200, "body: {}", full.body);
    let full_body = full.json();
    assert_eq!(
        full_body["data"].as_array().expect("data is array").len(),
        4
    );
    assert_eq!(full.header("x-total-count"), Some("4"));
    assert_eq!(full.header("x-result-count"), Some("4"));
    let alice_id = full_body["data"]
        .as_array()
        .expect("data is array")
        .iter()
        .find(|user| user["name"] == "alice")
        .expect("alice exists")["id"]
        .as_i64()
        .expect("alice id is integer");

    let page = send_json(
        server.addr,
        "GET",
        "/api/v1/user/?page=1&count=2",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(page.status, 200, "body: {}", page.body);
    assert_eq!(
        page.json()["data"].as_array().expect("data is array").len(),
        2
    );
    assert_eq!(page.header("x-total-count"), Some("4"));
    assert_eq!(page.header("x-result-count"), Some("2"));
    assert_eq!(page.header("x-page"), Some("1"));
    assert_eq!(page.header("x-page-size"), Some("2"));

    let count_only = send_json(
        server.addr,
        "GET",
        "/api/v1/user/?count=3",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(count_only.status, 200, "body: {}", count_only.body);
    assert_eq!(
        count_only.json()["data"]
            .as_array()
            .expect("data is array")
            .len(),
        3
    );
    assert_eq!(count_only.header("x-page"), Some("1"));
    assert_eq!(count_only.header("x-page-size"), Some("3"));
    assert_eq!(count_only.header("x-total-count"), Some("4"));

    let page_two = send_json(
        server.addr,
        "GET",
        "/api/v1/user/?page=2&count=3",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(page_two.status, 200, "body: {}", page_two.body);
    assert_eq!(
        page_two.json()["data"]
            .as_array()
            .expect("data is array")
            .len(),
        1
    );
    assert_eq!(page_two.header("x-page"), Some("2"));
    assert_eq!(page_two.header("x-page-size"), Some("3"));
    assert_eq!(page_two.header("x-total-count"), Some("4"));

    let page_default_size = send_json(
        server.addr,
        "GET",
        "/api/v1/user/?page=2",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(page_default_size.status, 200);
    assert_eq!(page_default_size.header("x-page"), Some("2"));
    assert_eq!(page_default_size.header("x-page-size"), Some("50"));

    for invalid in [
        "?page=0",
        "?count=0",
        "?count=201",
        "?page=abc",
        "?count=abc",
    ] {
        let response = send_json(
            server.addr,
            "GET",
            &format!("/api/v1/user/{invalid}"),
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(response.status, 422, "{invalid} body: {}", response.body);
    }

    let update_body = json!({
        "id": alice_id,
        "name": "alice2",
        "email": "alice2@example.com",
        "password": "newpass-123",
        "is_active": true,
        "is_superuser": false,
        "avatar": "avatar.png",
        "permissions": {"search": true},
        "settings": {"theme": "light"},
    })
    .to_string();
    let updated = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&update_body),
    )
    .await;
    assert_eq!(updated.status, 200, "body: {}", updated.body);

    let old_password_login = login(&server, "alice2", ALICE_PASSWORD).await;
    assert_unauthorized(&old_password_login);
    let alice_token = login_and_token(&server, "alice2", "newpass-123").await;
    let alice_current = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&alice_token),
        None,
    )
    .await
    .json();
    assert_eq!(alice_current["data"]["name"], "alice2");
    assert_eq!(alice_current["data"]["email"], "alice2@example.com");
    assert_eq!(alice_current["data"]["avatar"], "avatar.png");
    assert_eq!(
        alice_current["data"]["permissions"],
        json!({"search": true})
    );
    assert_eq!(alice_current["data"]["settings"], json!({"theme": "light"}));
    assert!(alice_current["data"].get("hashed_password").is_none());
    assert!(alice_current["data"].get("otp_secret").is_none());

    let disable_body = json!({
        "id": alice_id,
        "name": "alice2",
        "email": "alice2@example.com",
        "is_active": false,
        "is_superuser": false,
        "avatar": "avatar.png",
        "permissions": {"search": true},
        "settings": {"theme": "light"},
    })
    .to_string();
    let disabled = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&disable_body),
    )
    .await;
    assert_eq!(disabled.status, 200, "body: {}", disabled.body);
    assert_unauthorized(&login(&server, "alice2", "newpass-123").await);
    let stale_token = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&alice_token),
        None,
    )
    .await;
    assert_unauthorized(&stale_token);

    let deleted = send_json(
        server.addr,
        "DELETE",
        &format!("/api/v1/user/id/{alice_id}"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(deleted.status, 200, "body: {}", deleted.body);
    assert_eq!(deleted.json()["success"], true);

    let deleted_again = send_json(
        server.addr,
        "DELETE",
        &format!("/api/v1/user/id/{alice_id}"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(deleted_again.status, 404, "body: {}", deleted_again.body);

    let self_delete = send_json(
        server.addr,
        "DELETE",
        "/api/v1/user/id/1",
        Some(&admin_token),
        None,
    )
    .await;
    assert!(
        self_delete.status == 400 || self_delete.status == 409,
        "body: {}",
        self_delete.body
    );

    let demote_self = json!({
        "id": 1,
        "name": "admin",
        "email": "admin@movie-pilot.org",
        "is_active": true,
        "is_superuser": false,
        "permissions": {},
        "settings": {},
    })
    .to_string();
    let last_superuser = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&demote_self),
    )
    .await;
    assert_eq!(last_superuser.status, 409, "body: {}", last_superuser.body);

    let still_admin = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(still_admin.status, 200);
    assert_eq!(still_admin.json()["data"]["is_superuser"], true);

    server.stop().await;
}

#[tokio::test]
async fn system_settings_global_and_event_bus() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let no_token = send(server.addr, "GET", "/api/v1/system/global", &[], None).await;
    assert_eq!(no_token.status, 403, "body: {}", no_token.body);

    let wrong_token = send(
        server.addr,
        "GET",
        "/api/v1/system/global?token=wrong",
        &[],
        None,
    )
    .await;
    assert_eq!(wrong_token.status, 403, "body: {}", wrong_token.body);

    let global = send(
        server.addr,
        "GET",
        "/api/v1/system/global?token=moviepilot",
        &[],
        None,
    )
    .await;
    assert_eq!(global.status, 200, "body: {}", global.body);
    let global_body = global.json();
    assert_success_body(&global_body);
    assert_eq!(
        global_body["data"]["BACKEND_VERSION"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        global_body["data"]["FRONTEND_VERSION"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(global_body["data"]["BANGUMI_PROXY_ENABLE"], false);

    let mut receiver = server.state.events.subscribe();

    let missing = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/SITE_NAME",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(missing.status, 200, "body: {}", missing.body);
    assert_eq!(missing.json()["data"], json!({"value": null}));

    let set_name = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/SITE_NAME",
        Some(&admin_token),
        Some("\"OmniPilot\""),
    )
    .await;
    assert_eq!(set_name.status, 200, "body: {}", set_name.body);
    assert_eq!(set_name.json()["success"], true);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("config event arrives")
        .expect("broadcast succeeds");
    assert_eq!(event.event_type.as_str(), "config.updated");
    assert_eq!(
        event.data,
        json!({"key": "SITE_NAME", "value": "OmniPilot"})
    );

    let read_name = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/SITE_NAME",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(read_name.status, 200, "body: {}", read_name.body);
    assert_eq!(read_name.json()["data"], json!({"value": "OmniPilot"}));

    let nested = json!({"nested": [1, true, null]});
    let set_nested = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/NESTED",
        Some(&admin_token),
        Some(&nested.to_string()),
    )
    .await;
    assert_eq!(set_nested.status, 200, "body: {}", set_nested.body);
    let nested_event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("nested config event arrives")
        .expect("broadcast succeeds");
    assert_eq!(nested_event.data["value"], nested);

    let read_nested = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/NESTED",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(read_nested.json()["data"]["value"], nested);

    let invalid_json = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/BROKEN",
        Some(&admin_token),
        Some("{not json"),
    )
    .await;
    assert_eq!(invalid_json.status, 422, "body: {}", invalid_json.body);

    let unauthenticated = send(
        server.addr,
        "GET",
        "/api/v1/system/setting/SITE_NAME",
        &[],
        None,
    )
    .await;
    assert_unauthorized(&unauthenticated);

    server.stop().await;
}

#[tokio::test]
async fn readiness_returns_503_when_database_closed() {
    let server = TestServer::start().await;
    let ready = send(server.addr, "GET", "/health/ready", &[], None).await;
    assert_eq!(ready.status, 200);

    server.state.db.close().await;
    let unavailable = send(server.addr, "GET", "/health/ready", &[], None).await;
    assert_eq!(unavailable.status, 503, "body: {}", unavailable.body);
    assert_eq!(unavailable.json(), json!({"status": "unavailable"}));

    let live = send(server.addr, "GET", "/health/live", &[], None).await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json(), json!({"status": "ok"}));

    server.stop().await;
}

#[tokio::test]
async fn env_api_token_authenticates_active_superuser() {
    let server = TestServer::start_with_api_token(Some("env-api-token-1234567890")).await;
    initialize_admin(&server).await;

    let env_header = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", "env-api-token-1234567890")],
        None,
    )
    .await;
    assert_eq!(env_header.status, 200, "body: {}", env_header.body);
    assert_eq!(env_header.json()["data"]["name"], "admin");

    let persisted_token = send(
        server.addr,
        "GET",
        &format!("/api/v1/user/current?token={ADMIN_API_KEY}"),
        &[],
        None,
    )
    .await;
    assert_eq!(
        persisted_token.status, 200,
        "body: {}",
        persisted_token.body
    );
    assert_eq!(persisted_token.json()["data"]["name"], "admin");

    let wrong = send(
        server.addr,
        "GET",
        "/api/v1/user/current?token=wrong-env-token-1234567890",
        &[],
        None,
    )
    .await;
    assert_unauthorized(&wrong);

    server.stop().await;
}
