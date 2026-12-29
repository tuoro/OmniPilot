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
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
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
    assert_eq!(live.json(), json!({"status": "alive"}));

    server.stop().await;
}

#[tokio::test]
async fn health_and_initialization_flow() {
    let server = TestServer::start().await;

    let live = send(server.addr, "GET", "/health/live", &[], None).await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json(), json!({"status": "alive"}));

    let ready = send(server.addr, "GET", "/health/ready", &[], None).await;
    assert_eq!(ready.status, 200);
    assert_eq!(ready.json(), json!({"status": "ready"}));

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
    assert_eq!(unavailable.json(), json!({"status": "not_ready"}));

    let live = send(server.addr, "GET", "/health/live", &[], None).await;
    assert_eq!(live.status, 200);
    assert_eq!(live.json(), json!({"status": "alive"}));

    server.stop().await;
}

#[tokio::test]
async fn env_api_token_authenticates_active_superuser() {
    let server = TestServer::start_with_api_token(Some("env-api-token-1234567890")).await;
    let before_init = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", ADMIN_API_KEY)],
        None,
    )
    .await;
    assert_unauthorized(&before_init);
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

fn assert_validation_issue(response: &HttpResponse, expected_location: &[&str]) {
    assert_eq!(
        response.status, 422,
        "expected 422, got {}: {}",
        response.status, response.body
    );
    let body = response.json();
    assert_eq!(body["success"], false);
    assert_eq!(body["message"], "请求参数不正确");
    let data = body["data"]
        .as_array()
        .expect("422 data must be a non-empty array");
    assert!(!data.is_empty(), "422 data must not be empty");
    for issue in data {
        assert!(issue["location"].is_array());
        assert!(issue["message"].is_string());
        assert!(issue["error_type"].is_string());
    }
    let expected: Vec<Value> = expected_location.iter().map(|part| json!(part)).collect();
    assert_eq!(data[0]["location"], Value::Array(expected));
}

fn cookie_token_from_set_cookie(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .expect("cookie pair exists")
        .split_once('=')
        .expect("cookie has name=value")
        .1
        .to_owned()
}

fn sign_test_jwt(payload: &Value, secret: &str) -> String {
    use base64::Engine as _;
    use hmac::{Hmac, Mac as _};
    use sha2::Sha256;

    let header =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(payload).expect("payload encodes"));
    let signing_input = format!("{header}.{payload}");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key accepted");
    mac.update(signing_input.as_bytes());
    let signature =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{signing_input}.{signature}")
}

fn jwt_payload(token: &str) -> Value {
    use base64::Engine as _;
    let payload = token.split('.').nth(1).expect("payload segment exists");
    serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .expect("payload is base64url"),
    )
    .expect("payload is JSON")
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
}

fn crafted_resource_token(
    server: &TestServer,
    user_id: i64,
    username: &str,
    super_user: bool,
    exp: u64,
) -> String {
    let now = unix_now();
    sign_test_jwt(
        &json!({
            "exp": exp,
            "iat": now,
            "sub": user_id.to_string(),
            "username": username,
            "super_user": super_user,
            "level": 1,
            "purpose": "resource",
        }),
        &server.state.security.resource_secret_key,
    )
}

#[tokio::test]
async fn validation_errors_use_validation_issue_array() {
    let server = TestServer::start().await;
    let weak_init = initialize(&server, "admin", "abcdef", "valid-api-key-123456").await;
    assert_validation_issue(&weak_init, &["body", "password"]);
    let whitespace_init = initialize(&server, "admin", "      ", "valid-api-key-123456").await;
    assert_validation_issue(&whitespace_init, &["body", "password"]);
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let weak_create = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"weak","password":"123456"}"#),
    )
    .await;
    assert_validation_issue(&weak_create, &["body", "password"]);

    let empty_create = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"emptypass","password":""}"#),
    )
    .await;
    assert_validation_issue(&empty_create, &["body", "password"]);

    let otp_create = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"otpuser","password":"abc12345","is_otp":true}"#),
    )
    .await;
    assert_validation_issue(&otp_create, &["body", "is_otp"]);

    let current = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&admin_token),
        None,
    )
    .await;
    let admin_id = current.json()["data"]["id"].as_i64().expect("admin id");
    let otp_update = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&json!({"id": admin_id, "is_otp": true}).to_string()),
    )
    .await;
    assert_validation_issue(&otp_update, &["body", "is_otp"]);

    let missing_id = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"nobody"}"#),
    )
    .await;
    assert_validation_issue(&missing_id, &["body"]);

    let bad_page = send_json(
        server.addr,
        "GET",
        "/api/v1/user/?page=0",
        Some(&admin_token),
        None,
    )
    .await;
    assert_validation_issue(&bad_page, &["query", "page"]);

    let malformed_query = send_json(
        server.addr,
        "GET",
        "/api/v1/user/?page=not-a-number",
        Some(&admin_token),
        None,
    )
    .await;
    assert_validation_issue(&malformed_query, &["query"]);

    let bad_path = send_json(
        server.addr,
        "DELETE",
        "/api/v1/user/id/not-a-number",
        Some(&admin_token),
        None,
    )
    .await;
    assert_validation_issue(&bad_path, &["path"]);

    let bad_key = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/bad$key",
        Some(&admin_token),
        Some("1"),
    )
    .await;
    assert_validation_issue(&bad_key, &["path", "key"]);

    let long_key = "a".repeat(129);
    let long_key_response = send_json(
        server.addr,
        "POST",
        &format!("/api/v1/system/setting/{long_key}"),
        Some(&admin_token),
        Some("1"),
    )
    .await;
    assert_validation_issue(&long_key_response, &["path", "key"]);

    let bad_get_key = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/bad$key",
        Some(&admin_token),
        None,
    )
    .await;
    assert_validation_issue(&bad_get_key, &["path", "key"]);

    let huge_value = json!("a".repeat(70_000)).to_string();
    let huge_response = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/HUGE",
        Some(&admin_token),
        Some(&huge_value),
    )
    .await;
    assert_validation_issue(&huge_response, &["body"]);

    let token_number = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/API_TOKEN",
        Some(&admin_token),
        Some("123"),
    )
    .await;
    assert_validation_issue(&token_number, &["body"]);

    let token_short = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/API_TOKEN",
        Some(&admin_token),
        Some(r#""short-token""#),
    )
    .await;
    assert_validation_issue(&token_short, &["body"]);

    let token_long = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/API_TOKEN",
        Some(&admin_token),
        Some(&json!("a".repeat(257)).to_string()),
    )
    .await;
    assert_validation_issue(&token_long, &["body"]);

    let invalid_json = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/BROKEN",
        Some(&admin_token),
        Some("{not json"),
    )
    .await;
    assert_validation_issue(&invalid_json, &["body"]);

    server.stop().await;
}

#[tokio::test]
async fn login_throttle_locks_after_five_failures_and_returns_retry_after() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;

    for attempt in 0..5 {
        let response = login(&server, "admin", "wrong-password").await;
        assert_unauthorized(&response);
        assert_eq!(
            response.json()["message"],
            "用户名或密码错误",
            "attempt {attempt}: {}",
            response.body
        );
    }
    let locked = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_eq!(locked.status, 429, "body: {}", locked.body);
    assert_eq!(locked.json()["success"], false);
    let retry_after = locked
        .header("retry-after")
        .expect("429 includes Retry-After")
        .parse::<u64>()
        .expect("Retry-After is numeric");
    assert!((1..=30).contains(&retry_after), "retry_after={retry_after}");

    let locked_variant = login(&server, "ADMIN", ADMIN_PASSWORD).await;
    assert_eq!(locked_variant.status, 429, "body: {}", locked_variant.body);

    let spoofed_forwarded_for = send(
        server.addr,
        "POST",
        "/api/v1/login/access-token",
        &[
            h("Content-Type", "application/x-www-form-urlencoded"),
            h("X-Forwarded-For", "203.0.113.9"),
        ],
        Some(&format!(
            "username=admin&password={ADMIN_PASSWORD}&grant_type=password"
        )),
    )
    .await;
    assert_eq!(
        spoofed_forwarded_for.status, 429,
        "X-Forwarded-For must not bypass throttle: {}",
        spoofed_forwarded_for.body
    );

    for _ in 0..5 {
        let response = login(&server, "ghost", "wrong-password").await;
        assert_unauthorized(&response);
        assert_eq!(response.json()["message"], "用户名或密码错误");
    }
    let ghost_locked = login(&server, "ghost", "wrong-password").await;
    assert_eq!(ghost_locked.status, 429, "body: {}", ghost_locked.body);

    server.stop().await;
}

#[tokio::test]
async fn successful_login_clears_failures_and_enumeration_is_uniform() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let create_inactive = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(
            &json!({
                "name": "inactive",
                "password": "abc12345",
                "is_active": false,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(
        create_inactive.status, 200,
        "body: {}",
        create_inactive.body
    );
    let create_active = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"alice","password":"abc12345"}"#),
    )
    .await;
    assert_eq!(create_active.status, 200, "body: {}", create_active.body);

    let unknown = login(&server, "nobody", "abc12345").await;
    assert_unauthorized(&unknown);
    assert_eq!(unknown.json()["message"], "用户名或密码错误");

    let inactive = login(&server, "inactive", "abc12345").await;
    assert_unauthorized(&inactive);
    assert_eq!(inactive.json()["message"], "用户名或密码错误");

    let wrong_active = login(&server, "alice", "wrong-password").await;
    assert_unauthorized(&wrong_active);
    assert_eq!(wrong_active.json()["message"], "用户名或密码错误");

    let active = login(&server, "alice", "abc12345").await;
    assert_eq!(active.status, 200, "body: {}", active.body);

    for _ in 0..4 {
        let response = login(&server, "admin", "wrong-password").await;
        assert_unauthorized(&response);
    }
    let cleared = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_eq!(cleared.status, 200, "body: {}", cleared.body);
    for _ in 0..4 {
        let response = login(&server, "admin", "wrong-password").await;
        assert_eq!(response.status, 401, "body: {}", response.body);
    }
    let still_allowed = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_eq!(still_allowed.status, 200, "body: {}", still_allowed.body);

    let admin_id = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&admin_token),
        None,
    )
    .await
    .json()["data"]["id"]
        .as_i64()
        .expect("admin id");
    server
        .state
        .users
        .update(
            admin_id,
            &mp_storage::UserPatch {
                is_otp: Some(true),
                ..mp_storage::UserPatch::default()
            },
        )
        .await
        .expect("otp flag is set for legacy account");
    let mfa = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_unauthorized(&mfa);
    assert_eq!(mfa.header("x-mfa-required"), Some("true"));
    assert_eq!(mfa.json()["message"], "需要二次验证");

    server.stop().await;
}

#[tokio::test]
async fn concurrent_initialization_creates_exactly_one_admin() {
    let server = TestServer::start().await;
    let addr = server.addr;
    let body = json!({
        "username": "admin",
        "password": ADMIN_PASSWORD,
        "confirm_password": ADMIN_PASSWORD,
        "api_key": ADMIN_API_KEY,
    })
    .to_string();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let body = body.clone();
        handles.push(tokio::spawn(async move {
            send_json(
                addr,
                "POST",
                "/api/v1/login/initialization",
                None,
                Some(&body),
            )
            .await
        }));
    }
    let mut statuses = Vec::new();
    for handle in handles {
        let response = handle.await.expect("initialization task joins");
        statuses.push(response.status);
    }
    assert_eq!(statuses.iter().filter(|status| **status == 200).count(), 1);
    assert_eq!(statuses.iter().filter(|status| **status == 409).count(), 7);
    let token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;
    assert!(!token.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn concurrent_logins_all_succeed_with_bounded_argon2() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let addr = server.addr;
    let body = format!("username=admin&password={ADMIN_PASSWORD}&grant_type=password");
    let mut handles = Vec::new();
    for _ in 0..8 {
        let body = body.clone();
        handles.push(tokio::spawn(async move {
            send(
                addr,
                "POST",
                "/api/v1/login/access-token",
                &[h("Content-Type", "application/x-www-form-urlencoded")],
                Some(&body),
            )
            .await
        }));
    }
    for handle in handles {
        let response = handle.await.expect("login task joins");
        assert_eq!(response.status, 200, "body: {}", response.body);
        let value = response.json();
        assert!(
            value["access_token"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn middleware_refreshes_resource_cookie_for_valid_bearer() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;

    let login_response = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_eq!(login_response.status, 200, "body: {}", login_response.body);
    let access_token = login_response.json()["access_token"]
        .as_str()
        .expect("access_token is a string")
        .to_owned();
    let login_cookie = login_response
        .header("set-cookie")
        .expect("login sets resource cookie")
        .to_owned();
    assert!(!login_cookie.contains("; Secure"), "cookie={login_cookie}");
    let fresh_resource = cookie_token_from_set_cookie(&login_cookie);
    let current = send_json(
        server.addr,
        "GET",
        "/api/v1/user/current",
        Some(&access_token),
        None,
    )
    .await;
    let admin_id = current.json()["data"]["id"].as_i64().expect("admin id");

    let with_fresh_cookie = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {access_token}")),
            h("Cookie", &format!("MoviePilot={fresh_resource}")),
        ],
        None,
    )
    .await;
    assert_eq!(
        with_fresh_cookie.status, 200,
        "body: {}",
        with_fresh_cookie.body
    );
    assert!(
        with_fresh_cookie.header("set-cookie").is_none(),
        "fresh cookie must not be refreshed"
    );

    let missing_cookie = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("Authorization", &format!("Bearer {access_token}"))],
        None,
    )
    .await;
    assert_eq!(missing_cookie.status, 200, "body: {}", missing_cookie.body);
    assert!(
        missing_cookie.header("set-cookie").is_some(),
        "missing resource cookie must be reissued"
    );

    let invalid_cookie = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {access_token}")),
            h("Cookie", "MoviePilot=invalid-token"),
        ],
        None,
    )
    .await;
    assert_eq!(invalid_cookie.status, 200, "body: {}", invalid_cookie.body);
    assert!(invalid_cookie.header("set-cookie").is_some());

    let now = unix_now();
    let short_ttl = crafted_resource_token(&server, admin_id, "admin", true, now + 5);
    let refreshed = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {access_token}")),
            h("Cookie", &format!("MoviePilot={short_ttl}")),
        ],
        None,
    )
    .await;
    assert_eq!(refreshed.status, 200, "body: {}", refreshed.body);
    let refreshed_cookie = refreshed
        .header("set-cookie")
        .expect("short TTL cookie must be refreshed");
    let refreshed_token = cookie_token_from_set_cookie(refreshed_cookie);
    assert_ne!(refreshed_token, short_ttl);
    assert!(jwt_payload(&refreshed_token)["exp"].as_u64().expect("exp") > now + 5);

    let mismatched = crafted_resource_token(&server, 999, "other", false, now + 3600);
    let mismatch_response = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {access_token}")),
            h("Cookie", &format!("MoviePilot={mismatched}")),
        ],
        None,
    )
    .await;
    assert_eq!(
        mismatch_response.status, 200,
        "body: {}",
        mismatch_response.body
    );
    let mismatch_cookie = mismatch_response
        .header("set-cookie")
        .expect("mismatched identity cookie must be refreshed");
    assert_ne!(cookie_token_from_set_cookie(mismatch_cookie), mismatched);

    let long_lived = crafted_resource_token(&server, admin_id, "admin", true, now + 1700);
    let no_refresh = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {access_token}")),
            h("Cookie", &format!("MoviePilot={long_lived}")),
        ],
        None,
    )
    .await;
    assert_eq!(no_refresh.status, 200, "body: {}", no_refresh.body);
    assert!(
        no_refresh.header("set-cookie").is_none(),
        "cookie with at least one third TTL left must not be refreshed"
    );

    let secure_refresh = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[
            h("Authorization", &format!("Bearer {access_token}")),
            h("X-Forwarded-Proto", "https"),
        ],
        None,
    )
    .await;
    assert_eq!(secure_refresh.status, 200, "body: {}", secure_refresh.body);
    let secure_cookie = secure_refresh
        .header("set-cookie")
        .expect("secure refresh sets cookie");
    assert!(secure_cookie.contains("; Secure"), "cookie={secure_cookie}");

    let form_body = format!("username=admin&password={ADMIN_PASSWORD}&grant_type=password");
    let https_login = send(
        server.addr,
        "POST",
        "/api/v1/login/access-token",
        &[
            h("Content-Type", "application/x-www-form-urlencoded"),
            h("X-Forwarded-Proto", "https"),
        ],
        Some(&form_body),
    )
    .await;
    assert_eq!(https_login.status, 200, "body: {}", https_login.body);
    let https_cookie = https_login
        .header("set-cookie")
        .expect("https login sets cookie");
    assert!(https_cookie.contains("; Secure"), "cookie={https_cookie}");

    let api_key_request = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", ADMIN_API_KEY)],
        None,
    )
    .await;
    assert_eq!(
        api_key_request.status, 200,
        "body: {}",
        api_key_request.body
    );
    assert!(api_key_request.header("set-cookie").is_none());

    let cookie_only = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("Cookie", &format!("MoviePilot={fresh_resource}"))],
        None,
    )
    .await;
    assert_unauthorized(&cookie_only);
    assert!(cookie_only.header("set-cookie").is_none());

    server.stop().await;
}

#[tokio::test]
async fn system_settings_validation_redaction_cache_and_global_defaults() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let global = send(
        server.addr,
        "GET",
        "/api/v1/system/global?token=moviepilot",
        &[],
        None,
    )
    .await;
    assert_eq!(global.status, 200, "body: {}", global.body);
    let data = global.json()["data"].clone();
    assert_eq!(data["BANGUMI_PROXY_ENABLE"], false);
    assert_eq!(data["BANGUMI_IMAGE_DOMAIN"], "");
    assert_eq!(data["FANART_IMAGE_DOMAIN"], "");
    assert_eq!(data["TMDB_IMAGE_DOMAIN"], "image.tmdb.org");
    assert_eq!(data["GLOBAL_IMAGE_CACHE"], false);
    assert_eq!(data["WALLPAPER_ROTATION_INTERVAL"], 60);
    assert_eq!(data["FRONTEND_VERSION"], env!("CARGO_PKG_VERSION"));
    assert_eq!(data["BACKEND_VERSION"], env!("CARGO_PKG_VERSION"));

    let mut receiver = server.state.events.subscribe();

    let set_secret = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/MY_SECRET",
        Some(&admin_token),
        Some("\"top-secret\""),
    )
    .await;
    assert_eq!(set_secret.status, 200, "body: {}", set_secret.body);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("secret event arrives")
        .expect("broadcast succeeds");
    assert_eq!(
        event.data,
        json!({"key": "MY_SECRET", "value": "[REDACTED]"})
    );
    let read_secret = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/MY_SECRET",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(read_secret.json()["data"]["value"], "top-secret");

    let set_key = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/FOO_KEY",
        Some(&admin_token),
        Some("42"),
    )
    .await;
    assert_eq!(set_key.status, 200, "body: {}", set_key.body);
    let key_event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("key event arrives")
        .expect("broadcast succeeds");
    assert_eq!(
        key_event.data,
        json!({"key": "FOO_KEY", "value": "[REDACTED]"})
    );

    let set_plain = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/DISPLAY_NAME",
        Some(&admin_token),
        Some("\"hello\""),
    )
    .await;
    assert_eq!(set_plain.status, 200, "body: {}", set_plain.body);
    let plain_event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("plain event arrives")
        .expect("broadcast succeeds");
    assert_eq!(
        plain_event.data,
        json!({"key": "DISPLAY_NAME", "value": "hello"})
    );

    let prime_global = send(
        server.addr,
        "GET",
        "/api/v1/system/global?token=moviepilot",
        &[],
        None,
    )
    .await;
    assert_eq!(
        prime_global.json()["data"]["TMDB_IMAGE_DOMAIN"],
        "image.tmdb.org"
    );
    let set_tmdb = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/TMDB_IMAGE_DOMAIN",
        Some(&admin_token),
        Some("\"images.example\""),
    )
    .await;
    assert_eq!(set_tmdb.status, 200, "body: {}", set_tmdb.body);
    let _ = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await;
    let updated_global = send(
        server.addr,
        "GET",
        "/api/v1/system/global?token=moviepilot",
        &[],
        None,
    )
    .await;
    assert_eq!(
        updated_global.json()["data"]["TMDB_IMAGE_DOMAIN"],
        "images.example"
    );

    let set_rotation = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/WALLPAPER_ROTATION_INTERVAL",
        Some(&admin_token),
        Some("120"),
    )
    .await;
    assert_eq!(set_rotation.status, 200, "body: {}", set_rotation.body);
    let _ = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await;
    let rotated = send(
        server.addr,
        "GET",
        "/api/v1/system/global?token=moviepilot",
        &[],
        None,
    )
    .await;
    assert_eq!(rotated.json()["data"]["WALLPAPER_ROTATION_INTERVAL"], 120);

    let cache_one = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/CACHE_CHECK",
        Some(&admin_token),
        Some("\"one\""),
    )
    .await;
    assert_eq!(cache_one.status, 200, "body: {}", cache_one.body);
    let _ = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await;
    let read_one = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/CACHE_CHECK",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(read_one.json()["data"]["value"], "one");
    let cache_two = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/CACHE_CHECK",
        Some(&admin_token),
        Some("\"two\""),
    )
    .await;
    assert_eq!(cache_two.status, 200, "body: {}", cache_two.body);
    let _ = tokio::time::timeout(Duration::from_secs(2), receiver.recv()).await;
    let read_two = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/CACHE_CHECK",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(read_two.json()["data"]["value"], "two");

    let old_key_auth = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", ADMIN_API_KEY)],
        None,
    )
    .await;
    assert_eq!(old_key_auth.status, 200, "body: {}", old_key_auth.body);

    let set_token = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/API_TOKEN",
        Some(&admin_token),
        Some("\"  new-api-token-1234567890  \""),
    )
    .await;
    assert_eq!(set_token.status, 200, "body: {}", set_token.body);
    let token_event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("token event arrives")
        .expect("broadcast succeeds");
    assert_eq!(
        token_event.data,
        json!({"key": "API_TOKEN", "value": "[REDACTED]"})
    );
    let read_token = send_json(
        server.addr,
        "GET",
        "/api/v1/system/setting/API_TOKEN",
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(
        read_token.json()["data"]["value"],
        "new-api-token-1234567890"
    );

    let old_key_after = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", ADMIN_API_KEY)],
        None,
    )
    .await;
    assert_unauthorized(&old_key_after);
    let new_key_after = send(
        server.addr,
        "GET",
        "/api/v1/user/current",
        &[h("X-API-KEY", "new-api-token-1234567890")],
        None,
    )
    .await;
    assert_eq!(new_key_after.status, 200, "body: {}", new_key_after.body);

    server.stop().await;
}

#[tokio::test]
async fn user_patch_semantics_over_http() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let created = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(
            &json!({
                "name": "alice",
                "email": "alice@example.com",
                "password": "abc12345",
                "is_active": true,
                "is_superuser": false,
                "avatar": "a.png",
                "permissions": {"search": true},
                "settings": {"theme": "dark"},
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(created.status, 200, "body: {}", created.body);

    let list = send_json(
        server.addr,
        "GET",
        "/api/v1/user/",
        Some(&admin_token),
        None,
    )
    .await;
    let alice = list.json()["data"]
        .as_array()
        .expect("user list is an array")
        .iter()
        .find(|user| user["name"] == "alice")
        .cloned()
        .expect("alice exists");
    let alice_id = alice["id"].as_i64().expect("alice id");

    let rename = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&json!({"id": alice_id, "name": "alice-renamed"}).to_string()),
    )
    .await;
    assert_eq!(rename.status, 200, "body: {}", rename.body);
    let after_rename = send_json(
        server.addr,
        "GET",
        "/api/v1/user/",
        Some(&admin_token),
        None,
    )
    .await;
    let alice = after_rename.json()["data"]
        .as_array()
        .expect("user list is an array")
        .iter()
        .find(|user| user["id"] == alice_id)
        .cloned()
        .expect("alice exists");
    assert_eq!(alice["name"], "alice-renamed");
    assert_eq!(alice["email"], "alice@example.com");
    assert_eq!(alice["avatar"], "a.png");
    assert_eq!(alice["is_active"], true);
    assert_eq!(alice["is_superuser"], false);
    assert_eq!(alice["permissions"], json!({"search": true}));
    assert_eq!(alice["settings"], json!({"theme": "dark"}));
    assert_eq!(
        login(&server, "alice-renamed", "abc12345").await.status,
        200
    );

    let clear_fields = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(
            &json!({
                "id": alice_id,
                "email": null,
                "avatar": null,
                "settings": {"theme": "light"},
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(clear_fields.status, 200, "body: {}", clear_fields.body);
    let after_clear = send_json(
        server.addr,
        "GET",
        "/api/v1/user/",
        Some(&admin_token),
        None,
    )
    .await;
    let alice = after_clear.json()["data"]
        .as_array()
        .expect("user list is an array")
        .iter()
        .find(|user| user["id"] == alice_id)
        .cloned()
        .expect("alice exists");
    assert_eq!(alice["email"], Value::Null);
    assert_eq!(alice["avatar"], Value::Null);
    assert_eq!(alice["name"], "alice-renamed");
    assert_eq!(alice["permissions"], json!({"search": true}));
    assert_eq!(alice["settings"], json!({"theme": "light"}));

    let empty_password = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&json!({"id": alice_id, "password": ""}).to_string()),
    )
    .await;
    assert_eq!(empty_password.status, 200, "body: {}", empty_password.body);
    assert_eq!(
        login(&server, "alice-renamed", "abc12345").await.status,
        200
    );

    let weak_password = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&json!({"id": alice_id, "password": "abcdef"}).to_string()),
    )
    .await;
    assert_validation_issue(&weak_password, &["body", "password"]);
    assert_eq!(
        login(&server, "alice-renamed", "abc12345").await.status,
        200
    );

    let otp_update = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&json!({"id": alice_id, "is_otp": true}).to_string()),
    )
    .await;
    assert_validation_issue(&otp_update, &["body", "is_otp"]);

    let password_change = send_json(
        server.addr,
        "PUT",
        "/api/v1/user/",
        Some(&admin_token),
        Some(&json!({"id": alice_id, "password": "xyz789!"}).to_string()),
    )
    .await;
    assert_eq!(
        password_change.status, 200,
        "body: {}",
        password_change.body
    );
    assert_eq!(
        login(&server, "alice-renamed", "abc12345").await.status,
        401
    );
    assert_eq!(login(&server, "alice-renamed", "xyz789!").await.status, 200);

    let addr = server.addr;
    let token_for_password = admin_token.clone();
    let token_for_profile = admin_token.clone();
    let password_task = tokio::spawn(async move {
        send_json(
            addr,
            "PUT",
            "/api/v1/user/",
            Some(&token_for_password),
            Some(&json!({"id": alice_id, "password": "newpass123"}).to_string()),
        )
        .await
    });
    let profile_task = tokio::spawn(async move {
        send_json(
            addr,
            "PUT",
            "/api/v1/user/",
            Some(&token_for_profile),
            Some(
                &json!({
                    "id": alice_id,
                    "name": "alice-concurrent",
                    "settings": {"theme": "concurrent"},
                })
                .to_string(),
            ),
        )
        .await
    });
    let password_response = password_task.await.expect("password task joins");
    let profile_response = profile_task.await.expect("profile task joins");
    assert_eq!(
        password_response.status, 200,
        "body: {}",
        password_response.body
    );
    assert_eq!(
        profile_response.status, 200,
        "body: {}",
        profile_response.body
    );
    let after_concurrent = send_json(
        server.addr,
        "GET",
        "/api/v1/user/",
        Some(&admin_token),
        None,
    )
    .await;
    let alice = after_concurrent.json()["data"]
        .as_array()
        .expect("user list is an array")
        .iter()
        .find(|user| user["id"] == alice_id)
        .cloned()
        .expect("alice exists");
    assert_eq!(alice["name"], "alice-concurrent");
    assert_eq!(alice["settings"], json!({"theme": "concurrent"}));
    assert_eq!(alice["permissions"], json!({"search": true}));
    assert_eq!(
        login(&server, "alice-concurrent", "newpass123")
            .await
            .status,
        200
    );

    let nopass = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"nopass"}"#),
    )
    .await;
    assert_eq!(nopass.status, 200, "body: {}", nopass.body);
    let nopass_login = login(&server, "nopass", "anything123").await;
    assert_unauthorized(&nopass_login);
    assert_eq!(nopass_login.json()["message"], "用户名或密码错误");

    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn data_directory_and_database_files_are_private() {
    use std::os::unix::fs::PermissionsExt as _;

    let server = TestServer::start().await;
    let dir = server._dir.path();
    assert_eq!(
        std::fs::metadata(dir)
            .expect("data dir exists")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    initialize_admin(&server).await;
    let db_path = dir.join("omnipilot.db");
    assert_eq!(
        std::fs::metadata(&db_path)
            .expect("db exists")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for name in [".secret_key", ".resource_secret_key"] {
        assert_eq!(
            std::fs::metadata(dir.join(name))
                .expect("secret file exists")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "{name} must be 0600"
        );
    }
    for suffix in ["-wal", "-shm"] {
        let mut path = db_path.as_os_str().to_os_string();
        path.push(suffix);
        let candidate = std::path::PathBuf::from(path);
        if candidate.exists() {
            assert_eq!(
                std::fs::metadata(&candidate)
                    .expect("sidecar exists")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{} must be 0600",
                candidate.display()
            );
        }
    }
    server.stop().await;
}

#[tokio::test]
async fn concurrent_wrong_passwords_cannot_bypass_throttle_lock() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let addr = server.addr;
    let body = "username=admin&password=wrong-password&grant_type=password".to_owned();
    let mut handles = Vec::new();
    for _ in 0..12 {
        let body = body.clone();
        handles.push(tokio::spawn(async move {
            send(
                addr,
                "POST",
                "/api/v1/login/access-token",
                &[h("Content-Type", "application/x-www-form-urlencoded")],
                Some(&body),
            )
            .await
        }));
    }
    let mut statuses = Vec::new();
    for handle in handles {
        statuses.push(handle.await.expect("login task joins").status);
    }
    assert_eq!(
        statuses.iter().filter(|status| **status == 401).count(),
        5,
        "statuses={statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|status| **status == 429).count(),
        7,
        "statuses={statuses:?}"
    );
    let correct = login(&server, "admin", ADMIN_PASSWORD).await;
    assert_eq!(correct.status, 429, "body: {}", correct.body);
    server.stop().await;
}

#[tokio::test]
async fn login_with_stale_bearer_keeps_new_users_resource_cookie() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let create_bob = send_json(
        server.addr,
        "POST",
        "/api/v1/user/",
        Some(&admin_token),
        Some(r#"{"name":"bob","password":"abc12345"}"#),
    )
    .await;
    assert_eq!(create_bob.status, 200, "body: {}", create_bob.body);
    let bob_login = login(&server, "bob", "abc12345").await;
    assert_eq!(bob_login.status, 200, "body: {}", bob_login.body);
    let bob_user_id = bob_login.json()["user_id"]
        .as_i64()
        .expect("bob user id is numeric");

    let form_body = "username=bob&password=abc12345".to_owned();
    let response = send(
        server.addr,
        "POST",
        "/api/v1/login/access-token",
        &[
            h("Content-Type", "application/x-www-form-urlencoded"),
            h("Authorization", &format!("Bearer {admin_token}")),
        ],
        Some(&form_body),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let cookies = response
        .headers
        .get("set-cookie")
        .expect("login response has Set-Cookie");
    assert_eq!(cookies.len(), 1, "exactly one Set-Cookie: {cookies:?}");
    let cookie_token = cookie_token_from_set_cookie(&cookies[0]);
    let payload = jwt_payload(&cookie_token);
    assert_eq!(payload["sub"], bob_user_id.to_string());
    assert_eq!(payload["username"], "bob");
    server.stop().await;
}

#[tokio::test]
async fn cache_invalidation_is_not_poisoned_by_concurrent_reads() {
    let server = TestServer::start().await;
    initialize_admin(&server).await;
    let admin_token = login_and_token(&server, "admin", ADMIN_PASSWORD).await;

    let prime = send_json(
        server.addr,
        "POST",
        "/api/v1/system/setting/CACHE_RACE",
        Some(&admin_token),
        Some("\"initial\""),
    )
    .await;
    assert_eq!(prime.status, 200, "body: {}", prime.body);

    for round in 0..20 {
        let new_value = format!("value-{round}");
        let addr = server.addr;
        let mut handles = Vec::new();
        for _ in 0..8 {
            let token = admin_token.clone();
            handles.push(tokio::spawn(async move {
                send_json(
                    addr,
                    "GET",
                    "/api/v1/system/setting/CACHE_RACE",
                    Some(&token),
                    None,
                )
                .await
            }));
        }
        let writer_token = admin_token.clone();
        let writer_body = json!(new_value.clone()).to_string();
        let writer = tokio::spawn(async move {
            send_json(
                addr,
                "POST",
                "/api/v1/system/setting/CACHE_RACE",
                Some(&writer_token),
                Some(&writer_body),
            )
            .await
        });
        for handle in handles {
            let response = handle.await.expect("reader task joins");
            assert_eq!(response.status, 200, "body: {}", response.body);
        }
        let written = writer.await.expect("writer task joins");
        assert_eq!(written.status, 200, "body: {}", written.body);
        let final_read = send_json(
            server.addr,
            "GET",
            "/api/v1/system/setting/CACHE_RACE",
            Some(&admin_token),
            None,
        )
        .await;
        assert_eq!(final_read.status, 200, "body: {}", final_read.body);
        assert_eq!(
            final_read.json()["data"]["value"],
            new_value,
            "round {round}: cache must serve the last committed value"
        );
    }
    server.stop().await;
}
