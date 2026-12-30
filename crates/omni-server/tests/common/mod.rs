#![allow(dead_code, unreachable_pub)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use omni_core::{AppConfig, TrustedProxies};
use omni_server::{AppState, build_app, init_state};
use serde_json::Value;
use tower::ServiceExt as _;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-server-test-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temp dir creates");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub struct TestApp {
    pub state: AppState,
    pub app: Router,
    pub _dir: TempDir,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub access_token: String,
    pub cookie: String,
    pub user: Value,
}

pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
}

impl HttpResponse {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or_else(|error| {
            panic!(
                "response is not JSON ({error}): {}",
                String::from_utf8_lossy(&self.bytes)
            )
        })
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

pub enum Auth<'a> {
    None,
    Bearer(&'a str),
    ApiKey(&'a str),
    Cookie(&'a str),
}

impl TestApp {
    pub async fn new(label: &str) -> Self {
        Self::new_with_trusted_proxies(label, TrustedProxies::empty()).await
    }

    pub async fn new_with_trusted_proxies(label: &str, trusted_proxies: TrustedProxies) -> Self {
        let dir = TempDir::new(label);
        let config = AppConfig {
            host: "127.0.0.1".to_owned(),
            port: 0,
            data_dir: dir.path.clone(),
            api_prefix: "/api/v1".to_owned(),
            db_url: None,
            secret_key: Some("server-test-secret-key-0123456789abcdef".to_owned()),
            resource_secret_key: Some("server-test-resource-key-0123456789abcdef".to_owned()),
            vault_key: Some("server-test-vault-key-0123456789abcdef".to_owned()),
            api_token: None,
            access_token_expire_minutes: 60,
            resource_token_expire_seconds: 90,
            config_cache_max_capacity: 128,
            trusted_proxies,
            emby_enabled: false,
            emby_bind: "127.0.0.1:0".to_owned(),
        };
        let state = init_state(config).await.expect("test state initializes");
        let app = build_app(state.clone());
        Self {
            state,
            app,
            _dir: dir,
        }
    }

    pub fn build_request(
        &self,
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(CONTENT_TYPE, "application/json");
        match auth {
            Auth::None => {}
            Auth::Bearer(token) => {
                builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
            }
            Auth::ApiKey(key) => {
                builder = builder.header("x-api-key", key);
            }
            Auth::Cookie(cookie) => {
                builder = builder.header(COOKIE, format!("omnipilot_resource={cookie}"));
            }
        }
        let body = match body {
            Some(value) => Body::from(serde_json::to_vec(value).expect("body serializes")),
            None => Body::empty(),
        };
        let mut request = builder.body(body).expect("request builds");
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
        request
    }

    pub fn build_request_from_addr(
        &self,
        addr: SocketAddr,
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
    ) -> Request<Body> {
        let mut request = self.build_request(method, path, auth, body);
        request.extensions_mut().insert(ConnectInfo(addr));
        request
    }

    pub fn build_request_from_ip(
        &self,
        ip: [u8; 4],
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
    ) -> Request<Body> {
        self.build_request_from_addr(SocketAddr::from((ip, 40_000)), method, path, auth, body)
    }

    pub async fn request_from_addr(
        &self,
        addr: SocketAddr,
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
    ) -> HttpResponse {
        let request = self.build_request_from_addr(addr, method, path, auth, body);
        self.execute(request).await
    }

    pub async fn request_from_ip(
        &self,
        ip: [u8; 4],
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
    ) -> HttpResponse {
        let request = self.build_request_from_ip(ip, method, path, auth, body);
        self.execute(request).await
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
    ) -> HttpResponse {
        let request = self.build_request(method, path, auth, body);
        self.execute(request).await
    }

    pub async fn execute(&self, request: Request<Body>) -> HttpResponse {
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("router responds");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .expect("body collects")
            .to_vec();
        HttpResponse {
            status,
            headers,
            bytes,
        }
    }

    pub async fn initialize(&self, username: &str, password: &str, api_key: &str) -> HttpResponse {
        self.request(
            Method::POST,
            "/api/v1/auth/initialization",
            Auth::None,
            Some(&serde_json::json!({
                "username": username,
                "password": password,
                "confirm_password": password,
                "api_key": api_key,
            })),
        )
        .await
    }

    pub async fn login(&self, username: &str, password: &str) -> Session {
        let response = self
            .request(
                Method::POST,
                "/api/v1/auth/login",
                Auth::None,
                Some(&serde_json::json!({
                    "username": username,
                    "password": password,
                })),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "login failed: {}",
            response.text()
        );
        let cookie = response
            .headers
            .get(SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .and_then(|value| value.split_once('='))
            .map(|(_, value)| value.to_owned())
            .expect("login sets resource cookie");
        let body = response.json();
        Session {
            access_token: body["access_token"]
                .as_str()
                .expect("access token")
                .to_owned(),
            cookie,
            user: body["user"].clone(),
        }
    }

    pub async fn bootstrap_admin(&self, label: &str) -> (Session, String) {
        let api_key = format!("test-api-key-{label}-0123456789");
        let response = self.initialize("admin", "AdminPass123!", &api_key).await;
        assert_eq!(
            response.status,
            StatusCode::CREATED,
            "init failed: {}",
            response.text()
        );
        let session = self.login("admin", "AdminPass123!").await;
        (session, api_key)
    }
}

pub async fn spawn_router(router: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock listener binds");
    let addr = listener.local_addr().expect("mock local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}
