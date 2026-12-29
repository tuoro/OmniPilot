//! 封面 DNS Pinning 客户端在宿主代理环境变量存在时仍必须直连固定地址。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use omni_clients::{HttpClient, ProviderKind};
use url::Url;

fn spawn_http_mock(response: &'static [u8]) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock listener binds");
    let addr = listener.local_addr().expect("mock addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let _ = stream.write_all(response);
        }
    });
    (addr, hits)
}

#[tokio::test]
async fn pinned_proxy_child() {
    if std::env::var("PINNED_PROXY_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let (target_addr, target_hits) = spawn_http_mock(
        b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nPINNED-BYTES",
    );
    let port = target_addr.port();
    let url = Url::parse(&format!("http://pinned.example.test:{port}/poster.jpg"))
        .expect("pinned url parses");
    let http = HttpClient::new(2, 2).expect("http client creates");
    let addrs = [SocketAddr::from(([127, 0, 0, 1], port))];
    let bytes = http
        .get_bytes_pinned(
            ProviderKind::Tmdb,
            &url,
            Some("pinned.example.test"),
            &addrs,
            &[],
            Duration::from_secs(5),
            &[],
        )
        .await
        .expect("pinned GET must bypass host proxy");
    assert_eq!(bytes, b"PINNED-BYTES");
    assert_eq!(target_hits.load(Ordering::SeqCst), 1);
    println!("PINNED_OK");
}

#[tokio::test]
async fn pinned_client_ignores_host_proxy_environment() {
    let (proxy_addr, proxy_hits) = spawn_http_mock(
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let proxy_url = format!("http://{proxy_addr}");
    let exe = std::env::current_exe().expect("current test exe");
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args(["--exact", "pinned_proxy_child", "--nocapture"])
            .env("PINNED_PROXY_CHILD", "1")
            .env("HTTP_PROXY", &proxy_url)
            .env("http_proxy", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("https_proxy", &proxy_url)
            .env("ALL_PROXY", &proxy_url)
            .env("all_proxy", &proxy_url)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
    })
    .await
    .expect("child task joins")
    .expect("child process runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "pinned child failed with proxy env\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("PINNED_OK"),
        "child did not report pinned success\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "pinned client must not connect to HTTP_PROXY"
    );
}
