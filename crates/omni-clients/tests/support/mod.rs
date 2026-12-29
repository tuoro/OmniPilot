//! 集成测试用的轻量 mock HTTP 服务与临时 SQLite 仓储。
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omni_storage::{Database, MetadataCacheRepo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 一次被 mock 服务接收到的 HTTP 请求。
#[derive(Debug, Clone)]
pub(crate) struct MockRequest {
    /// 请求方法。
    pub(crate) method: String,
    /// 原始 request target（含 query）。
    pub(crate) target: String,
    /// 不含 query 的路径。
    pub(crate) path: String,
    /// 原始 query 字符串。
    pub(crate) query: String,
    /// 小写 header 名到值的映射。
    pub(crate) headers: HashMap<String, String>,
    /// 请求体。
    pub(crate) body: Vec<u8>,
}

impl MockRequest {
    /// 取解码后的 query 参数。
    pub(crate) fn query_param(&self, name: &str) -> Option<String> {
        let url = url::Url::parse(&format!("http://mock.local{}", self.target)).ok()?;
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// query 中是否存在该参数。
    pub(crate) fn has_query_param(&self, name: &str) -> bool {
        self.query_param(name).is_some()
    }
}

/// mock 服务返回的响应。
#[derive(Debug, Clone)]
pub(crate) struct MockResponse {
    /// HTTP 状态码。
    pub(crate) status: u16,
    /// 额外响应头。
    pub(crate) headers: Vec<(String, String)>,
    /// 响应体。
    pub(crate) body: Vec<u8>,
    /// 是否使用 `Transfer-Encoding: chunked` 发送（不设置 Content-Length）。
    pub(crate) chunked: bool,
    /// 发送响应前的延迟。
    pub(crate) delay: Option<Duration>,
}

impl MockResponse {
    /// 创建带状态码的空响应。
    pub(crate) fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            chunked: false,
            delay: None,
        }
    }

    /// 文本响应。
    pub(crate) fn text(status: u16, text: &str) -> Self {
        Self::new(status).body(text.as_bytes().to_vec())
    }

    /// JSON 响应。
    pub(crate) fn json(status: u16, value: serde_json::Value) -> Self {
        let body = serde_json::to_vec(&value).expect("mock json serializes");
        Self::new(status)
            .header("Content-Type", "application/json")
            .body(body)
    }

    /// 设置响应体。
    pub(crate) fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    /// 追加响应头。
    pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// 以 chunked 方式发送响应体。
    pub(crate) fn chunked(mut self) -> Self {
        self.chunked = true;
        self
    }

    /// 延迟发送响应。
    pub(crate) fn delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

/// 基于 `tokio::net::TcpListener` 的轻量 mock HTTP 服务（HTTP/1.1，一连接一请求）。
pub(crate) struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    /// 启动服务；`handler` 为每个请求生成响应。
    pub(crate) async fn start<F>(handler: F) -> Self
    where
        F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("mock listener binds");
        let addr = listener.local_addr().expect("mock listener has an address");
        let requests: Arc<Mutex<Vec<MockRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<F> = Arc::new(handler);
        let task_requests = Arc::clone(&requests);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                let requests = Arc::clone(&task_requests);
                tokio::spawn(async move {
                    let _ = serve_connection(stream, handler, requests).await;
                });
            }
        });
        Self {
            addr,
            requests,
            handle,
        }
    }

    /// `http://127.0.0.1:{port}` 形式的 base URL。
    pub(crate) fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// 已接收请求的快照。
    pub(crate) fn requests(&self) -> Vec<MockRequest> {
        self.requests
            .lock()
            .expect("mock requests lock is not poisoned")
            .clone()
    }

    /// 已接收请求数。
    pub(crate) fn request_count(&self) -> usize {
        self.requests
            .lock()
            .expect("mock requests lock is not poisoned")
            .len()
    }

    /// 已接收请求的路径列表（按时间顺序）。
    pub(crate) fn paths(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|request| request.path)
            .collect()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn serve_connection<F>(
    mut stream: TcpStream,
    handler: Arc<F>,
    requests: Arc<Mutex<Vec<MockRequest>>>,
) -> std::io::Result<()>
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    let Some(request) = read_request(&mut stream).await? else {
        return Ok(());
    };
    requests
        .lock()
        .expect("mock requests lock is not poisoned")
        .push(request.clone());
    let response = handler(&request);
    if let Some(delay) = response.delay {
        tokio::time::sleep(delay).await;
    }
    write_response(&mut stream, &response).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<MockRequest>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated request",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target.clone(), String::new()),
    };
    Ok(Some(MockRequest {
        method,
        target,
        path,
        query,
        headers,
        body,
    }))
}

async fn write_response(stream: &mut TcpStream, response: &MockResponse) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason);
    let mut has_length = false;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if response.chunked {
        head.push_str("Transfer-Encoding: chunked\r\n");
    } else if !has_length {
        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if response.chunked {
        for chunk in response.body.chunks(16 * 1024) {
            if chunk.is_empty() {
                continue;
            }
            stream
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .await?;
            stream.write_all(chunk).await?;
            stream.write_all(b"\r\n").await?;
        }
        stream.write_all(b"0\r\n\r\n").await?;
    } else {
        stream.write_all(&response.body).await?;
    }
    Ok(())
}

/// 测试用临时目录（Drop 时清理）。
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 创建带唯一名称的临时目录。
    pub(crate) fn new(label: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-clients-{}-{label}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("test temp dir is created");
        Self { path }
    }

    /// 目录路径。
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 创建带 `metadata_cache` 表的测试仓储；返回的临时目录必须存活到测试结束。
pub(crate) async fn test_repo(label: &str) -> (MetadataCacheRepo, TempDir) {
    let dir = TempDir::new(label);
    let db_path = dir.path().join("omnipilot.db");
    let database = Database::init(&format!("sqlite://{}", db_path.display()), 1)
        .await
        .expect("test database initializes");
    let repo = MetadataCacheRepo::new(database.pool().clone());
    (repo, dir)
}
