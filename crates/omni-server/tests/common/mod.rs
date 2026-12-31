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
            subsonic_enabled: false,
            subsonic_bind: "127.0.0.1:0".to_owned(),
            abs_enabled: false,
            abs_bind: "127.0.0.1:0".to_owned(),
        };
        let state = init_state(config).await.expect("test state initializes");
        let app = build_app(state.clone());
        Self {
            state,
            app,
            _dir: dir,
        }
    }

    /// 测试夹具：替换音乐文件 I/O 信号量并重建路由（仅影响当前测试实例）。
    #[allow(dead_code)]
    pub fn with_music_file_io_semaphore(
        mut self,
        semaphore: std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Self {
        self.state.music = self
            .state
            .music
            .clone()
            .with_file_io_semaphore_for_tests(semaphore);
        self.app = build_app(self.state.clone());
        self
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

/// 构造最小合法 M4B（ISOBMFF）测试夹具：ftyp + moov（mvhd/mp4a 音轨/chpl 章节）。
pub fn synthetic_m4b(duration_secs: u32, chapters: &[(f64, &str)]) -> Vec<u8> {
    build_m4b(duration_secs, chapters, None)
}

/// 构造带嵌入封面（`covr`/`data` JPEG）的最小合法 M4B 测试夹具。
pub fn synthetic_m4b_with_cover(
    duration_secs: u32,
    chapters: &[(f64, &str)],
    cover_jpeg: &[u8],
) -> Vec<u8> {
    build_m4b(duration_secs, chapters, Some(cover_jpeg))
}

fn build_m4b(duration_secs: u32, chapters: &[(f64, &str)], cover_jpeg: Option<&[u8]>) -> Vec<u8> {
    fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).expect("box fits u32");
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }
    fn pack_language(code: &str) -> u16 {
        let mut value = 0u16;
        for byte in &code.as_bytes()[..3] {
            value = (value << 5) | u16::from(byte - 0x60);
        }
        value
    }
    let timescale = 1_000u32;
    let duration = duration_secs.saturating_mul(timescale);
    let mut mvhd_payload = vec![0u8; 4];
    mvhd_payload.extend_from_slice(&0u32.to_be_bytes());
    mvhd_payload.extend_from_slice(&0u32.to_be_bytes());
    mvhd_payload.extend_from_slice(&timescale.to_be_bytes());
    mvhd_payload.extend_from_slice(&duration.to_be_bytes());
    let mvhd = mp4_box(b"mvhd", &mvhd_payload);

    let mut mdhd_payload = vec![0u8; 4];
    mdhd_payload.extend_from_slice(&0u32.to_be_bytes());
    mdhd_payload.extend_from_slice(&0u32.to_be_bytes());
    mdhd_payload.extend_from_slice(&timescale.to_be_bytes());
    mdhd_payload.extend_from_slice(&duration.to_be_bytes());
    mdhd_payload.extend_from_slice(&pack_language("eng").to_be_bytes());
    mdhd_payload.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_box(b"mdhd", &mdhd_payload);

    let mut hdlr_payload = vec![0u8; 8];
    hdlr_payload.extend_from_slice(b"soun");
    hdlr_payload.extend_from_slice(&[0u8; 12]);
    let hdlr = mp4_box(b"hdlr", &hdlr_payload);

    let mut mp4a_payload = vec![0u8; 16];
    mp4a_payload.extend_from_slice(&2u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&16u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&0u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&0u16.to_be_bytes());
    mp4a_payload.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
    let mp4a = mp4_box(b"mp4a", &mp4a_payload);
    let mut stsd_payload = vec![0u8; 4];
    stsd_payload.extend_from_slice(&1u32.to_be_bytes());
    stsd_payload.extend_from_slice(&mp4a);
    let stsd = mp4_box(b"stsd", &stsd_payload);
    let stbl = mp4_box(b"stbl", &stsd);
    let minf = mp4_box(b"minf", &stbl);
    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&mdhd);
    mdia_payload.extend_from_slice(&hdlr);
    mdia_payload.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_payload);
    let mut trak_payload = Vec::new();
    trak_payload.extend_from_slice(&mp4_box(b"tkhd", &[0u8; 8]));
    trak_payload.extend_from_slice(&mdia);
    let trak = mp4_box(b"trak", &trak_payload);

    let mut chpl_payload = vec![0u8; 4];
    chpl_payload.push(u8::try_from(chapters.len()).expect("chapter count fits u8"));
    for (start_secs, title) in chapters {
        let ticks = (start_secs * 10_000_000.0) as u64;
        chpl_payload.extend_from_slice(&ticks.to_be_bytes());
        let bytes = title.as_bytes();
        chpl_payload.push(u8::try_from(bytes.len()).expect("title fits u8"));
        chpl_payload.extend_from_slice(bytes);
    }
    let chpl = mp4_box(b"chpl", &chpl_payload);
    let mut udta_payload = chpl;
    if let Some(cover) = cover_jpeg {
        let mut data_payload = vec![0, 0, 0, 13, 0, 0, 0, 0];
        data_payload.extend_from_slice(cover);
        let data = mp4_box(b"data", &data_payload);
        let covr = mp4_box(b"covr", &data);
        let ilst = mp4_box(b"ilst", &covr);
        let mut meta_payload = vec![0, 0, 0, 0];
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"mdir");
        hdlr.extend_from_slice(&[0u8; 12]);
        meta_payload.extend_from_slice(&mp4_box(b"hdlr", &hdlr));
        meta_payload.extend_from_slice(&ilst);
        let meta = mp4_box(b"meta", &meta_payload);
        udta_payload.extend_from_slice(&meta);
    }
    let udta = mp4_box(b"udta", &udta_payload);

    let mut moov_payload = Vec::new();
    moov_payload.extend_from_slice(&mvhd);
    moov_payload.extend_from_slice(&trak);
    moov_payload.extend_from_slice(&udta);
    let moov = mp4_box(b"moov", &moov_payload);

    let mut data = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");
    data.extend_from_slice(&moov);
    data
}

/// 对任意协议路由器执行一次请求（带 ConnectInfo 供限流使用）。
pub async fn execute_router(router: &Router, request: Request<Body>) -> HttpResponse {
    let response = router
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

/// 构造带 JSON / 表单 / 原始 body 的协议请求。
pub fn protocol_request(
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from(body)).expect("request builds");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    request
}
