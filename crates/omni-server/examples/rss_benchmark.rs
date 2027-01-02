//! OmniPilot release RSS steady-state benchmark (pure Rust example).
//!
//! Starts local mock HTML/RSS/JSON sites plus the release `omnipilot` binary,
//! then drives repeated rounds of concurrent aggregate searches, SSE streams,
//! torrent-cache writes/eviction and site CRUD while a background thread samples
//! server RSS at high frequency. After the steady-state rounds it also runs one
//! malicious nested-HTML/500-row round and includes that round in the runtime
//! peak sample.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::State;
use axum::http::header::{AUTHORIZATION, CONNECTION, CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::net::TcpListener;

const ITEMS_PER_SITE: usize = 60;
const SEARCHES_PER_ROUND: usize = 12;
const SSE_PER_ROUND: usize = 3;
const RSS_SAMPLE_INTERVAL_MS: u64 = 15;
const CACHE_HARD_CAP: u64 = 2000;
const CACHE_REFILL_ATTEMPTS: usize = 3;
const MALICIOUS_ROW_COUNT: usize = 500;
const MALICIOUS_NESTING_DEPTH: usize = 2000;
const MAX_HTML_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

const DEFAULT_ROUNDS: usize = 6;
const DEFAULT_WARMUP_ROUNDS: usize = 2;
const DEFAULT_STEADY_BUDGET_MB: f64 = 26.0;
const DEFAULT_PEAK_BUDGET_MB: f64 = 29.0;
const DEFAULT_GROWTH_BUDGET_MB: f64 = 2.0;

const HELP: &str = "\
OmniPilot release RSS steady-state benchmark (pure Rust example)

Usage:
  cargo run --release -p omni-server --example rss_benchmark -- [OPTIONS]

Options:
  --rounds <N>              Steady-state rounds to run (default: 6)
  --warmup-rounds <N>       Warmup rounds to run first (default: 2)
  --steady-budget-mb <MB>   Max steady end-of-round RSS in MiB (default: 26)
  --peak-budget-mb <MB>     Max runtime/malicious peak RSS in MiB (default: 29)
  --growth-budget-mb <MB>   Max round-1-to-last RSS growth in MiB (default: 2)
  --server-bin <PATH>       Release omnipilot binary (auto-detected if omitted)
  -h, --help                Show this help
";

type BenchResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn fail<T>(message: impl Into<String>) -> BenchResult<T> {
    let message: String = message.into();
    Err(message.into())
}

struct Args {
    server_bin: Option<PathBuf>,
    rounds: usize,
    warmup_rounds: usize,
    steady_budget_mb: f64,
    peak_budget_mb: f64,
    growth_budget_mb: f64,
    help: bool,
}

fn take_value(
    args: &mut impl Iterator<Item = String>,
    name: &str,
    inline: Option<&str>,
) -> Result<String, String> {
    match inline {
        Some(value) => Ok(value.to_owned()),
        None => args
            .next()
            .ok_or_else(|| format!("missing value for {name}")),
    }
}

fn parse_count(raw: &str, name: &str) -> Result<usize, String> {
    raw.parse::<usize>()
        .map_err(|_| format!("invalid value for {name}: '{raw}'"))
}

fn parse_budget(raw: &str, name: &str) -> Result<f64, String> {
    let value = raw
        .parse::<f64>()
        .map_err(|_| format!("invalid value for {name}: '{raw}'"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("invalid value for {name}: '{raw}'"));
    }
    Ok(value)
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        server_bin: None,
        rounds: DEFAULT_ROUNDS,
        warmup_rounds: DEFAULT_WARMUP_ROUNDS,
        steady_budget_mb: DEFAULT_STEADY_BUDGET_MB,
        peak_budget_mb: DEFAULT_PEAK_BUDGET_MB,
        growth_budget_mb: DEFAULT_GROWTH_BUDGET_MB,
        help: false,
    };
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (arg.clone(), None),
        };
        match name.as_str() {
            "--help" | "-h" => parsed.help = true,
            "--rounds" => {
                let raw = take_value(&mut args, &name, inline.as_deref())?;
                parsed.rounds = parse_count(&raw, &name)?;
            }
            "--warmup-rounds" => {
                let raw = take_value(&mut args, &name, inline.as_deref())?;
                parsed.warmup_rounds = parse_count(&raw, &name)?;
            }
            "--steady-budget-mb" => {
                let raw = take_value(&mut args, &name, inline.as_deref())?;
                parsed.steady_budget_mb = parse_budget(&raw, &name)?;
            }
            "--peak-budget-mb" => {
                let raw = take_value(&mut args, &name, inline.as_deref())?;
                parsed.peak_budget_mb = parse_budget(&raw, &name)?;
            }
            "--growth-budget-mb" => {
                let raw = take_value(&mut args, &name, inline.as_deref())?;
                parsed.growth_budget_mb = parse_budget(&raw, &name)?;
            }
            "--server-bin" | "--binary" => {
                let raw = take_value(&mut args, &name, inline.as_deref())?;
                parsed.server_bin = Some(PathBuf::from(raw));
            }
            other => return Err(format!("unrecognized argument '{other}'")),
        }
    }
    Ok(parsed)
}

fn mb_to_kb(mb: f64) -> u64 {
    (mb * 1024.0).round() as u64
}

/// Return the current RSS of `pid` in KiB, or `None` if unreadable.
fn read_rss_kb(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        if let Some(kb) = read_proc_rss_kb(pid) {
            return Some(kb);
        }
    }
    read_ps_rss_kb(pid)
}

#[cfg(target_os = "linux")]
fn read_proc_rss_kb(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let value = rest.split_whitespace().next()?;
            return value.parse::<u64>().ok();
        }
    }
    None
}

fn read_ps_rss_kb(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next()?.trim();
    line.parse::<u64>().ok()
}

struct RssSampler {
    stop: Arc<AtomicBool>,
    samples: Arc<Mutex<Vec<u64>>>,
    handle: Option<JoinHandle<()>>,
}

impl RssSampler {
    fn start(pid: u32, interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = Arc::clone(&stop);
        let samples_thread = Arc::clone(&samples);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                if let Some(rss_kb) = read_rss_kb(pid) {
                    samples_thread
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(rss_kb);
                }
                thread::sleep(interval);
            }
        });
        Self {
            stop,
            samples,
            handle: Some(handle),
        }
    }

    fn snapshot(&self) -> (u64, usize) {
        let samples = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let peak = samples.iter().copied().max().unwrap_or(0);
        (peak, samples.len())
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RssSampler {
    fn drop(&mut self) {
        self.stop();
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn create_temp_data_dir() -> BenchResult<TempDirGuard> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = env::temp_dir().join(format!(
        "omnipilot-route-a-rss-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&path)?;
    Ok(TempDirGuard { path })
}

fn free_port() -> BenchResult<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn resolve_server_bin(explicit: Option<&Path>) -> BenchResult<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return fail(format!("server binary not found: {}", path.display()));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = env::current_exe() {
        if let Some(release_dir) = exe.parent().and_then(Path::parent) {
            candidates.push(release_dir.join("omnipilot"));
            candidates.push(release_dir.join("omni-server"));
        }
    }
    if let Some(target_dir) = env::var_os("CARGO_TARGET_DIR") {
        let target_dir = PathBuf::from(target_dir);
        candidates.push(target_dir.join("release").join("omnipilot"));
        candidates.push(target_dir.join("release").join("omni-server"));
    }
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join("target/release/omnipilot"));
        candidates.push(cwd.join("target/release/omni-server"));
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest.parent().and_then(Path::parent) {
        candidates.push(root.join("target/release/omnipilot"));
        candidates.push(root.join("target/release/omni-server"));
    }
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    let tried = candidates
        .iter()
        .map(|candidate| candidate.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    fail(format!(
        "release server binary not found (tried {tried}); run `cargo build --release -p omni-server` or pass --server-bin <path>"
    ))
}

fn spawn_drain<R: Read + Send + 'static>(
    reader: R,
    sink: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let buffered = BufReader::new(reader);
        for line in buffered.lines() {
            let Ok(text) = line else { break };
            let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.len() == 40 {
                guard.pop_front();
            }
            guard.push_back(text.trim_end().to_owned());
        }
    })
}

struct ChildGuard {
    child: Child,
    stdout_drain: Option<JoinHandle<()>>,
    stderr_drain: Option<JoinHandle<()>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl ChildGuard {
    fn spawn(bin: &Path, port: u16, data_dir: &Path) -> BenchResult<Self> {
        let mut command = Command::new(bin);
        command
            .arg("serve")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to spawn {}: {error}", bin.display()))?;
        let stdout_tail = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let stdout_drain = child
            .stdout
            .take()
            .map(|reader| spawn_drain(reader, Arc::clone(&stdout_tail)));
        let stderr_drain = child
            .stderr
            .take()
            .map(|reader| spawn_drain(reader, Arc::clone(&stderr_tail)));
        Ok(Self {
            child,
            stdout_drain,
            stderr_drain,
            stderr_tail,
        })
    }

    fn id(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let status = self.child.wait();
        if let Some(handle) = self.stdout_drain.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_drain.take() {
            let _ = handle.join();
        }
        if status.is_ok_and(|status| !status.success()) {
            let tail = self
                .stderr_tail
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if !tail.is_empty() {
                let text = tail.into_iter().collect::<Vec<_>>().join("\n");
                eprintln!("server stderr tail:\n{text}");
            }
        }
    }
}

struct MockTaskGuard(Vec<tokio::task::JoinHandle<()>>);

impl Drop for MockTaskGuard {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

struct MockServer {
    port: u16,
    handle: tokio::task::JoinHandle<()>,
}

struct SiteMockState {
    port: u16,
}

async fn close_connection(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

async fn spawn_site_mock() -> BenchResult<MockServer> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = Router::new()
        .fallback(site_handler)
        .with_state(Arc::new(SiteMockState { port }))
        .layer(axum::middleware::map_response(close_connection));
    let handle = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            eprintln!("mock site server error: {error}");
        }
    });
    Ok(MockServer { port, handle })
}

fn rows_range(page: usize) -> std::ops::Range<usize> {
    let start = page.saturating_sub(1).saturating_mul(ITEMS_PER_SITE);
    start..start.saturating_add(ITEMS_PER_SITE)
}

fn title_for(keyword: &str, index: usize, prefix: &str) -> String {
    const QUALITIES: [&str; 4] = [
        "2160p DV HDR10+ BluRay 中字",
        "1080p WEB-DL H265 国语",
        "1080p BluRay 中字",
        "720p WEB-DL H264",
    ];
    const PROMOS: [&str; 6] = ["2xFree", "Free", "50%", "30%", "2xUp", ""];
    let title = format!(
        "{prefix} {keyword} S01E{:02} {} {}",
        index % 9 + 1,
        QUALITIES[index % 4],
        PROMOS[index % 6]
    );
    title.trim().to_owned()
}

fn description_for(keyword: &str, index: usize) -> String {
    format!(
        "{keyword} episode {index} release notes {}1080p 中字",
        "details ".repeat(12)
    )
}

fn wrap_html(rows: &[String]) -> String {
    format!(
        "<!doctype html><html><body><table class=\"torrents\"><tbody>{}</tbody></table></body></html>",
        rows.join("")
    )
}

fn html_row(base: &str, keyword: &str, index: usize, extra_html: &str) -> String {
    let title = title_for(keyword, index, "HTML");
    let description = description_for(keyword, index);
    let size = format!("{}.5 GB", (index % 9) + 1);
    let seeders = 100 + index % 50;
    let leechers = 10 + index % 7;
    let completed = 5 + index % 3;
    let hr = if index % 11 == 0 { "H&R" } else { "" };
    format!(
        "<tr class=\"torrents\"><td class=\"rowfollow\">Movie{extra_html}</td><td class=\"rowfollow\"><table class=\"torrentname\"><tr><td class=\"embedded\"><a href=\"{base}/html/details.php?id={index}\" title=\"{title}\">{title}</a><br><span>{description}</span></td></tr></table></td><td class=\"rowfollow\">1</td><td class=\"rowfollow\">2025-01-01 12:00:00</td><td class=\"rowfollow\">{size}</td><td class=\"rowfollow\">{seeders}</td><td class=\"rowfollow\">{leechers}</td><td class=\"rowfollow\">{completed}</td><td class=\"rowfollow\"><a href=\"{base}/html/download.php?id={index}\">download</a></td><td class=\"rowfollow\">{hr}</td></tr>"
    )
}

fn minimal_row(base: &str, keyword: &str, index: usize, extra: &str) -> String {
    let title = format!("Malicious {keyword} S01E01 1080p");
    let completed = 1000 + index;
    let leechers = 10 + index % 7;
    format!(
        "<tr><td class=\"rowfollow\"><table class=\"torrentname\"><tr><td class=\"embedded\"><a href=\"{base}/html/details.php?id={index}\" title=\"{title}\">{title}</a>{extra}</td></tr></table></td><td class=\"rowfollow\"><a href=\"{base}/html/download.php?id={index}\">download</a></td><td class=\"rowfollow\">{completed}</td><td class=\"rowfollow\">{leechers}</td><td class=\"rowfollow\">2025-01-01 12:00:00</td></tr>"
    )
}

fn malicious_html(base: &str, keyword: &str) -> BenchResult<String> {
    let nested = format!(
        "{}{}",
        "<div class=\"promo\">a".repeat(MALICIOUS_NESTING_DEPTH),
        "</div>".repeat(MALICIOUS_NESTING_DEPTH)
    );
    let mut rows = Vec::with_capacity(MALICIOUS_ROW_COUNT);
    rows.push(minimal_row(base, keyword, 0, &nested));
    for index in 1..MALICIOUS_ROW_COUNT {
        rows.push(minimal_row(base, keyword, index, ""));
    }
    let body = wrap_html(&rows);
    if body.len() > MAX_HTML_RESPONSE_BYTES {
        return fail(format!(
            "malicious HTML payload exceeds {MAX_HTML_RESPONSE_BYTES} bytes"
        ));
    }
    Ok(body)
}

fn html_page(port: u16, keyword: &str, page: usize) -> BenchResult<String> {
    let base = format!("http://127.0.0.1:{port}");
    if keyword.to_ascii_lowercase().contains("malicious") {
        return malicious_html(&base, keyword);
    }
    let rows: Vec<String> = rows_range(page)
        .map(|index| html_row(&base, keyword, index, ""))
        .collect();
    Ok(wrap_html(&rows))
}

fn rss_page(port: u16, keyword: &str, page: usize) -> String {
    let base = format!("http://127.0.0.1:{port}");
    let mut items = String::new();
    for index in rows_range(page) {
        let title = title_for(keyword, index, "RSS");
        let description = description_for(keyword, index);
        let size = ((index % 9) + 1) as u64 * 1024 * 1024 * 1024 + 123_456;
        let promo = ["2xFree", "Free", "50%", "30%", "2xUp", ""][index % 6];
        let download_factor: f64 = match promo {
            "2xFree" | "Free" => 0.0,
            "50%" => 0.5,
            "30%" => 0.3,
            _ => 1.0,
        };
        let upload_factor: f64 = if promo == "2xFree" || promo == "2xUp" {
            2.0
        } else {
            1.0
        };
        let seeders = 100 + index % 50;
        let peers = 10 + index % 7;
        let grabs = 5 + index % 3;
        let imdb = 1_000_000 + index;
        items.push_str(&format!(
            "<item><title>{title}</title><description>{description}</description><link>{base}/rss/details.php?id={index}</link><enclosure url=\"{base}/rss/download.php?id={index}\" length=\"{size}\" type=\"application/x-bittorrent\"/><torznab:attr name=\"seeders\" value=\"{seeders}\"/><torznab:attr name=\"peers\" value=\"{peers}\"/><torznab:attr name=\"grabs\" value=\"{grabs}\"/><torznab:attr name=\"size\" value=\"{size}\"/><torznab:attr name=\"downloadvolumefactor\" value=\"{download_factor:.1}\"/><torznab:attr name=\"uploadvolumefactor\" value=\"{upload_factor:.1}\"/><torznab:attr name=\"imdb\" value=\"tt{imdb}\"/><torznab:attr name=\"category\" value=\"2000\"/></item>"
        ));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel><title>Mock Torznab</title>{items}</channel></rss>"
    )
}

fn json_page(port: u16, keyword: &str, page: usize) -> String {
    let base = format!("http://127.0.0.1:{port}");
    let mut data = Vec::new();
    for index in rows_range(page) {
        let title = title_for(keyword, index, "JSON");
        let description = description_for(keyword, index);
        let size = ((index % 9) + 1) as u64 * 1024 * 1024 * 1024 + 654_321;
        data.push(json!({
            "id": index,
            "attributes": {
                "name": title,
                "description": description,
                "size": size,
                "seeders": 100 + index % 50,
                "leechers": 10 + index % 7,
                "completed": 5 + index % 3,
                "created_at": "2025-01-01T12:00:00Z",
                "download_link": format!("{base}/json/download.php?id={index}"),
                "details_link": format!("{base}/json/details.php?id={index}"),
                "freeleech": index % 6 == 0,
                "doubleup": index % 6 == 0,
                "imdb": format!("tt{}", 2_000_000 + index),
            }
        }));
    }
    serde_json::to_string(&json!({ "data": data })).unwrap_or_else(|_| "{\"data\":[]}".to_owned())
}

async fn site_handler(State(state): State<Arc<SiteMockState>>, uri: Uri) -> Response {
    let query = uri.query().unwrap_or("");
    let mut search = None;
    let mut q = None;
    let mut page_raw = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if value.is_empty() {
            continue;
        }
        match key.as_ref() {
            "search" => search = Some(value.into_owned()),
            "q" => q = Some(value.into_owned()),
            "page" => page_raw = Some(value.into_owned()),
            _ => {}
        }
    }
    let keyword: String = search
        .or(q)
        .unwrap_or_else(|| "Show".to_owned())
        .chars()
        .take(120)
        .collect();
    let page: usize = page_raw.and_then(|raw| raw.parse().ok()).unwrap_or(1);
    let path = uri.path();
    if path.starts_with("/html") {
        match html_page(state.port, &keyword, page) {
            Ok(body) => text_response(StatusCode::OK, "text/html; charset=utf-8", body),
            Err(error) => text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain; charset=utf-8",
                error.to_string(),
            ),
        }
    } else if path.starts_with("/rss") {
        text_response(
            StatusCode::OK,
            "application/rss+xml; charset=utf-8",
            rss_page(state.port, &keyword, page),
        )
    } else if path.starts_with("/json") {
        text_response(
            StatusCode::OK,
            "application/json; charset=utf-8",
            json_page(state.port, &keyword, page),
        )
    } else {
        text_response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            "not found".to_owned(),
        )
    }
}

#[derive(Default)]
struct DownloaderState {
    qb_torrents: HashMap<String, Value>,
    tr_torrents: BTreeMap<u64, Value>,
    tr_next_id: u64,
}

async fn spawn_downloader_mock() -> BenchResult<MockServer> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let state = Arc::new(Mutex::new(DownloaderState::default()));
    let app = Router::new()
        .fallback(downloader_handler)
        .with_state(state)
        .layer(axum::middleware::map_response(close_connection));
    let handle = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            eprintln!("mock downloader server error: {error}");
        }
    });
    Ok(MockServer { port, handle })
}

fn text_response(status: StatusCode, content_type: &'static str, body: String) -> Response {
    (status, [(CONTENT_TYPE, content_type)], body).into_response()
}

fn json_response(value: Value) -> Response {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body).into_response()
}

fn lock_state(state: &Arc<Mutex<DownloaderState>>) -> std::sync::MutexGuard<'_, DownloaderState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn qb_authorized(headers: &HeaderMap) -> bool {
    headers
        .get(COOKIE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|cookie| cookie.contains("SID=bench-sid"))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn multipart_field(body: &[u8], name: &str) -> Option<String> {
    let needle = format!("name=\"{name}\"\r\n\r\n");
    let start = find_bytes(body, needle.as_bytes())? + needle.len();
    let end = find_bytes(&body[start..], b"\r\n--")? + start;
    Some(String::from_utf8_lossy(&body[start..end]).into_owned())
}

fn extract_btih(text: &str) -> Option<String> {
    let marker = "xt=urn:btih:";
    let start = text.find(marker)? + marker.len();
    let candidate = text.as_bytes().get(start..start + 40)?;
    if candidate.iter().all(u8::is_ascii_hexdigit) {
        Some(String::from_utf8_lossy(candidate).to_ascii_lowercase())
    } else {
        None
    }
}

fn extract_dn(text: &str) -> Option<String> {
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find("dn=") {
        let index = search_from + offset;
        let previous = text.as_bytes().get(index.wrapping_sub(1)).copied();
        if index > 0 && matches!(previous, Some(b'?') | Some(b'&')) {
            let rest = &text[index + 3..];
            let raw = rest.split('&').next().unwrap_or("");
            if !raw.is_empty() {
                let decoded = url::form_urlencoded::parse(format!("dn={raw}").as_bytes())
                    .next()
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                return Some(decoded);
            }
        }
        search_from = index + 3;
    }
    None
}

fn qb_add(state: &Arc<Mutex<DownloaderState>>, headers: &HeaderMap, body: &[u8]) -> Response {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let mut fields: HashMap<String, String> = HashMap::new();
    let mut urls = String::new();
    if content_type.starts_with("multipart/form-data") {
        if let Some(value) = multipart_field(body, "urls") {
            urls = value;
        }
        for key in ["savepath", "category", "tags", "paused"] {
            if let Some(value) = multipart_field(body, key) {
                fields.insert(key.to_owned(), value);
            }
        }
    } else {
        let text = String::from_utf8_lossy(body);
        for (key, value) in url::form_urlencoded::parse(text.as_bytes()) {
            match key.as_ref() {
                "urls" => urls = value.into_owned(),
                "savepath" | "category" | "tags" | "paused" => {
                    fields.insert(key.into_owned(), value.into_owned());
                }
                _ => {}
            }
        }
    }
    let Some(info_hash) = extract_btih(&urls) else {
        return text_response(StatusCode::OK, "text/plain", "Fails.".to_owned());
    };
    let name = extract_dn(&urls).unwrap_or_else(|| format!("Bench {}", &info_hash[..12]));
    let paused = fields.get("paused").is_some_and(|value| value == "true");
    let save_path = fields
        .get("savepath")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| "/downloads".to_owned());
    let category = fields.get("category").cloned().unwrap_or_default();
    let tags = fields.get("tags").cloned().unwrap_or_default();
    let mut guard = lock_state(state);
    if guard.qb_torrents.contains_key(&info_hash) {
        return text_response(StatusCode::OK, "text/plain", "Fails.".to_owned());
    }
    let entry = json!({
        "hash": info_hash,
        "name": name,
        "state": if paused { "pausedDL" } else { "downloading" },
        "progress": 0.25,
        "dlspeed": 1024,
        "upspeed": 128,
        "eta": 60,
        "size": 2048,
        "total_size": 2048,
        "save_path": save_path,
        "category": category,
        "tags": tags,
        "ratio": 0.5,
        "num_seeds": 2,
        "num_leechs": 1,
        "added_on": 1_700_000_000u64,
        "completion_on": 0,
        "dl_limit": -1,
        "up_limit": -1,
    });
    guard.qb_torrents.insert(info_hash, entry);
    text_response(StatusCode::OK, "text/plain", "Ok.".to_owned())
}

fn qb_action(state: &Arc<Mutex<DownloaderState>>, path: &str, body: &[u8]) -> Response {
    let text = String::from_utf8_lossy(body);
    let mut form: HashMap<String, String> = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(text.as_bytes()) {
        form.insert(key.into_owned(), value.into_owned());
    }
    let info_hash = form
        .get("hashes")
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    let mut guard = lock_state(state);
    if path.ends_with("/delete") {
        guard.qb_torrents.remove(&info_hash);
        return text_response(StatusCode::OK, "text/plain", String::new());
    }
    if let Some(torrent) = guard.qb_torrents.get_mut(&info_hash) {
        if path.ends_with("/pause") || path.ends_with("/stop") {
            torrent["state"] = json!("pausedDL");
        } else if path.ends_with("/resume") || path.ends_with("/start") {
            torrent["state"] = json!("downloading");
        } else if path.ends_with("/setDownloadLimit") {
            let limit = form
                .get("limit")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(-1);
            torrent["dl_limit"] = json!(limit);
        } else if path.ends_with("/setUploadLimit") {
            let limit = form
                .get("limit")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(-1);
            torrent["up_limit"] = json!(limit);
        } else if path.ends_with("/setCategory") {
            let category = form.get("category").cloned().unwrap_or_default();
            torrent["category"] = json!(category);
        } else if path.ends_with("/addTags") {
            let new_tags = form.get("tags").cloned().unwrap_or_default();
            let existing = torrent
                .get("tags")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let merged = if existing.is_empty() {
                new_tags
            } else {
                format!("{existing},{new_tags}")
            };
            torrent["tags"] = json!(merged);
        } else if path.ends_with("/setLocation") {
            let location = form.get("location").cloned().unwrap_or_default();
            torrent["save_path"] = json!(location);
        } else if path.ends_with("/setShareLimits") {
            let ratio = form
                .get("ratioLimit")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.5);
            torrent["ratio"] = json!(ratio);
        }
    }
    text_response(StatusCode::OK, "text/plain", String::new())
}

async fn downloader_handler(
    State(state): State<Arc<Mutex<DownloaderState>>>,
    request: axum::extract::Request,
) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let headers = request.headers().clone();
    let body = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let path = uri.path().to_owned();
    if method == Method::GET {
        match path.as_str() {
            "/api/v2/app/version" => {
                if !qb_authorized(&headers) {
                    return text_response(
                        StatusCode::FORBIDDEN,
                        "text/plain",
                        "Forbidden".to_owned(),
                    );
                }
                return text_response(StatusCode::OK, "text/plain", "v4.6.0".to_owned());
            }
            "/api/v2/torrents/info" => {
                if !qb_authorized(&headers) {
                    return text_response(
                        StatusCode::FORBIDDEN,
                        "text/plain",
                        "Forbidden".to_owned(),
                    );
                }
                let body = {
                    let guard = lock_state(&state);
                    let torrents: Vec<Value> = guard.qb_torrents.values().cloned().collect();
                    serde_json::to_vec(&Value::Array(torrents)).unwrap_or_else(|_| b"[]".to_vec())
                };
                return (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body)
                    .into_response();
            }
            _ => {
                return text_response(StatusCode::NOT_FOUND, "text/plain", "Not Found".to_owned());
            }
        }
    }
    if method == Method::POST {
        if path == "/api/v2/auth/login" {
            let body_text = String::from_utf8_lossy(&body);
            if body_text.contains("password=bench-pass") {
                return (
                    StatusCode::OK,
                    [
                        (CONTENT_TYPE, "text/plain"),
                        (SET_COOKIE, "SID=bench-sid; HttpOnly; Path=/"),
                    ],
                    "Ok.",
                )
                    .into_response();
            }
            return text_response(StatusCode::FORBIDDEN, "text/plain", "Fails.".to_owned());
        }
        if path == "/transmission/rpc" {
            return transmission_rpc(&state, &headers, &body);
        }
        if path.starts_with("/api/v2/") {
            if !qb_authorized(&headers) {
                return text_response(StatusCode::FORBIDDEN, "text/plain", "Forbidden".to_owned());
            }
            if path == "/api/v2/torrents/add" {
                return qb_add(&state, &headers, &body);
            }
            return qb_action(&state, &path, &body);
        }
    }
    text_response(StatusCode::NOT_FOUND, "text/plain", "Not Found".to_owned())
}

fn argument_ids(arguments: &Value) -> Vec<Value> {
    arguments
        .get("ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn tr_item_matches_ids(item: &Value, ids: &[Value]) -> bool {
    if ids.is_empty() {
        return true;
    }
    let item_id = item.get("id").and_then(Value::as_u64);
    let item_hash = item.get("hashString").and_then(Value::as_str);
    ids.iter().any(|id| {
        id.as_u64().is_some_and(|value| Some(value) == item_id)
            || id
                .as_str()
                .zip(item_hash)
                .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

fn tr_select_fields(item: &Value, fields: &[Value]) -> Value {
    if fields.is_empty() {
        return item.clone();
    }
    let Some(object) = item.as_object() else {
        return item.clone();
    };
    let mut selected = serde_json::Map::new();
    for field in fields {
        if let Some(name) = field.as_str() {
            if let Some(value) = object.get(name) {
                selected.insert(name.to_owned(), value.clone());
            }
        }
    }
    Value::Object(selected)
}

fn transmission_rpc(
    state: &Arc<Mutex<DownloaderState>>,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let expected_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("admin:bench-pass")
    );
    let authorized = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some(expected_auth.as_str());
    if !authorized {
        return text_response(
            StatusCode::UNAUTHORIZED,
            "text/plain",
            "Unauthorized".to_owned(),
        );
    }
    let session_id = headers
        .get("x-transmission-session-id")
        .and_then(|value| value.to_str().ok());
    if session_id != Some("bench-tr-session") {
        return (
            StatusCode::CONFLICT,
            [
                (CONTENT_TYPE, "text/plain"),
                (
                    HeaderName::from_static("x-transmission-session-id"),
                    "bench-tr-session",
                ),
            ],
            "409: Conflict",
        )
            .into_response();
    }
    let payload: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => {
            return text_response(
                StatusCode::BAD_REQUEST,
                "text/plain",
                "Bad Request".to_owned(),
            );
        }
    };
    let method_name = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let arguments = match payload.get("arguments") {
        Some(value) if value.is_object() => value.clone(),
        _ => json!({}),
    };
    let mut result_arguments = json!({});
    let mut guard = lock_state(state);
    match method_name {
        "session-get" => {
            result_arguments = json!({ "version": "4.0.6" });
        }
        "torrent-add" => {
            let link = arguments
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(info_hash) = extract_btih(link) else {
                return json_response(json!({
                    "result": "invalid or corrupt torrent file",
                    "arguments": {},
                }));
            };
            let name = extract_dn(link).unwrap_or_else(|| format!("Bench {}", &info_hash[..12]));
            let existing = guard
                .tr_torrents
                .values()
                .find(|item| {
                    item.get("hashString").and_then(Value::as_str) == Some(info_hash.as_str())
                })
                .cloned();
            if let Some(existing) = existing {
                result_arguments = json!({ "torrent-duplicate": existing });
            } else {
                guard.tr_next_id += 1;
                let id = guard.tr_next_id;
                let paused = arguments
                    .get("paused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let download_dir = arguments
                    .get("download-dir")
                    .and_then(Value::as_str)
                    .unwrap_or("/downloads");
                // 真实 Transmission 3.00 的 torrent-add 忽略 labels / seedRatioLimit / seedRatioMode。
                let labels = json!([]);
                let entry = json!({
                    "id": id,
                    "hashString": info_hash,
                    "name": name,
                    "status": if paused { 0 } else { 4 },
                    "percentDone": 0.25,
                    "rateDownload": 1024,
                    "rateUpload": 128,
                    "eta": 60,
                    "totalSize": 2048,
                    "downloadDir": download_dir,
                    "labels": labels,
                    "uploadRatio": 0.5,
                    "error": 0,
                    "errorString": "",
                    "addedDate": 1_700_000_000u64,
                    "doneDate": 0,
                    "downloadLimit": 0,
                    "uploadLimit": 0,
                    "downloadLimited": false,
                    "uploadLimited": false,
                    "peersSendingToUs": 2,
                    "peersGettingFromUs": 1,
                    "isFinished": false,
                });
                guard.tr_torrents.insert(id, entry.clone());
                result_arguments = json!({ "torrent-added": entry });
            }
        }
        "torrent-get" => {
            let ids = argument_ids(&arguments);
            let fields = arguments
                .get("fields")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let torrents: Vec<Value> = guard
                .tr_torrents
                .values()
                .filter(|item| tr_item_matches_ids(item, &ids))
                .map(|item| tr_select_fields(item, &fields))
                .collect();
            result_arguments = json!({ "torrents": torrents });
        }
        "torrent-stop" | "torrent-start" => {
            let ids = argument_ids(&arguments);
            let status = if method_name == "torrent-stop" { 0 } else { 4 };
            for torrent in guard.tr_torrents.values_mut() {
                if tr_item_matches_ids(torrent, &ids) {
                    torrent["status"] = json!(status);
                }
            }
        }
        "torrent-remove" => {
            let ids = argument_ids(&arguments);
            guard
                .tr_torrents
                .retain(|_, torrent| !tr_item_matches_ids(torrent, &ids));
        }
        "torrent-set" => {
            let ids = argument_ids(&arguments);
            for torrent in guard.tr_torrents.values_mut() {
                if !tr_item_matches_ids(torrent, &ids) {
                    continue;
                }
                if let Some(value) = arguments.get("downloadLimited").and_then(Value::as_bool) {
                    torrent["downloadLimited"] = json!(value);
                }
                if let Some(value) = arguments.get("downloadLimit").and_then(Value::as_i64) {
                    torrent["downloadLimit"] = json!(value);
                }
                if let Some(value) = arguments.get("uploadLimited").and_then(Value::as_bool) {
                    torrent["uploadLimited"] = json!(value);
                }
                if let Some(value) = arguments.get("uploadLimit").and_then(Value::as_i64) {
                    torrent["uploadLimit"] = json!(value);
                }
                if let Some(value) = arguments.get("labels") {
                    torrent["labels"] = value.clone();
                }
                if let Some(value) = arguments.get("seedRatioLimit").and_then(Value::as_f64) {
                    torrent["seedRatioLimit"] = json!(value);
                }
                if let Some(value) = arguments.get("seedRatioMode").and_then(Value::as_i64) {
                    torrent["seedRatioMode"] = json!(value);
                }
            }
        }
        "torrent-set-location" => {
            let ids = argument_ids(&arguments);
            let location = arguments
                .get("location")
                .and_then(Value::as_str)
                .unwrap_or("/downloads")
                .to_owned();
            for torrent in guard.tr_torrents.values_mut() {
                if tr_item_matches_ids(torrent, &ids) {
                    torrent["downloadDir"] = json!(location.clone());
                }
            }
        }
        _ => {}
    }
    json_response(json!({
        "result": "success",
        "arguments": result_arguments,
    }))
}

enum Auth<'a> {
    None,
    Bearer(&'a str),
    Cookie(&'a str),
}

struct HttpResponse {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(&self) -> BenchResult<Value> {
        serde_json::from_slice(&self.body).map_err(
            |error| -> Box<dyn std::error::Error + Send + Sync> {
                format!(
                    "response is not valid JSON: {error}: {}",
                    preview(&self.body)
                )
                .into()
            },
        )
    }
}

fn preview(bytes: &[u8]) -> String {
    let end = bytes.len().min(300);
    format!("{:?}", String::from_utf8_lossy(&bytes[..end]))
}

fn encode_component(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn page_items(payload: &Value) -> BenchResult<&[Value]> {
    let Some(object) = payload.as_object() else {
        return fail(format!("expected Page object, got {payload}"));
    };
    for key in ["items", "total", "page", "page_size"] {
        if !object.contains_key(key) {
            return fail(format!(
                "Page response missing {key:?}: {}",
                preview(payload.to_string().as_bytes())
            ));
        }
    }
    match object.get("items").and_then(Value::as_array) {
        Some(items) => Ok(items.as_slice()),
        None => fail("Page.items is not a list"),
    }
}

fn result_site_names(items: &[Value]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for context in items {
        let Some(torrent) = context.get("torrent_info").and_then(Value::as_object) else {
            continue;
        };
        if let Some(name) = torrent
            .get("site_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            names.insert(name.to_owned());
        }
    }
    names
}

fn sse_event_site_name(event: &Value) -> Option<String> {
    for key in ["page", "site"] {
        let Some(value) = event.get(key).and_then(Value::as_object) else {
            continue;
        };
        if let Some(name) = value
            .get("site_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    None
}

fn flush_sse(data_lines: &mut Vec<String>, events: &mut Vec<Value>) -> BenchResult<()> {
    if data_lines.is_empty() {
        return Ok(());
    }
    let raw = data_lines.join("\n");
    data_lines.clear();
    let value: Value = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "SSE data is not valid JSON: {error}: {}",
            preview(raw.as_bytes())
        )
    })?;
    let valid = value
        .as_object()
        .and_then(|object| object.get("type"))
        .is_some_and(Value::is_string);
    if !valid {
        return fail(format!(
            "SSE frame missing string 'type': {}",
            preview(raw.as_bytes())
        ));
    }
    events.push(value);
    Ok(())
}

fn parse_sse(payload: &[u8]) -> BenchResult<Vec<Value>> {
    let text = String::from_utf8_lossy(payload);
    let mut events = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            flush_sse(&mut data_lines, &mut events)?;
        } else if line.starts_with(':') {
            continue;
        } else if line.starts_with("event:") {
            return fail("unexpected named SSE event");
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        }
    }
    flush_sse(&mut data_lines, &mut events)?;
    Ok(events)
}

fn validate_sse_events(
    events: &[Value],
    expected_site_names: &BTreeSet<String>,
) -> BenchResult<String> {
    let mut types: Vec<&str> = Vec::with_capacity(events.len());
    for event in events {
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            return fail("SSE event missing string 'type'");
        };
        types.push(kind);
    }
    if types.contains(&"error") {
        let error = events
            .iter()
            .find(|event| event.get("type").and_then(Value::as_str) == Some("error"));
        let rendered = error.map(Value::to_string).unwrap_or_default();
        return fail(format!("SSE error event: {}", preview(rendered.as_bytes())));
    }
    let mut expected_types: Vec<&str> = vec!["start"];
    for _ in 0..expected_site_names.len() {
        expected_types.push("site");
        expected_types.push("result");
    }
    expected_types.push("done");
    if types != expected_types {
        return fail(format!(
            "SSE type sequence mismatch: got {types:?}, expected {expected_types:?}"
        ));
    }
    let mut site_event_names = BTreeSet::new();
    let mut result_event_site_names = BTreeSet::new();
    let mut result_context_names = BTreeSet::new();
    for event in events {
        match event.get("type").and_then(Value::as_str) {
            Some("site") => {
                if let Some(name) = sse_event_site_name(event) {
                    site_event_names.insert(name);
                }
            }
            Some("result") => {
                let name = sse_event_site_name(event);
                if let Some(name) = &name {
                    result_event_site_names.insert(name.clone());
                }
                let results = event
                    .get("results")
                    .and_then(Value::as_array)
                    .filter(|results| !results.is_empty());
                let Some(results) = results else {
                    return fail(format!("SSE result event for {name:?} has no results"));
                };
                result_context_names.extend(result_site_names(results));
            }
            _ => {}
        }
    }
    let done_names = events
        .last()
        .and_then(|event| event.get("results"))
        .and_then(Value::as_array)
        .map(|results| result_site_names(results))
        .unwrap_or_default();
    let checks: [(&str, &BTreeSet<String>); 4] = [
        ("site events", &site_event_names),
        ("result event sites", &result_event_site_names),
        ("result event results", &result_context_names),
        ("done results", &done_names),
    ];
    for (label, names) in checks {
        let missing: Vec<&String> = expected_site_names.difference(names).collect();
        if !missing.is_empty() {
            return fail(format!(
                "SSE {label} missing sites {missing:?}; got {:?}",
                names.iter().collect::<Vec<_>>()
            ));
        }
    }
    let join = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(",");
    Ok(format!(
        "types={}; site events={}; result sites={}; result results={}; done results={}",
        types.join(","),
        join(&site_event_names),
        join(&result_event_site_names),
        join(&result_context_names),
        join(&done_names)
    ))
}

fn keyword_match_len(text: &str) -> Option<usize> {
    let prefix = ["Show-", "Stream-", "Malicious-"]
        .into_iter()
        .find(|prefix| text.starts_with(prefix))?;
    let mut rest = text.get(prefix.len()..)?;
    let mut consumed = prefix.len();
    if !rest.starts_with('r') {
        return None;
    }
    rest = rest.get(1..)?;
    consumed += 1;
    if let Some(after_dash) = rest.strip_prefix('-') {
        rest = after_dash;
        consumed += 1;
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    rest = rest.get(digits..)?;
    consumed += digits;
    if !rest.starts_with('-') {
        return None;
    }
    rest = rest.get(1..)?;
    consumed += 1;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    Some(consumed + digits)
}

fn extract_cache_keyword(title: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for prefix in ["Show-", "Stream-", "Malicious-"] {
        for (index, _) in title.match_indices(prefix) {
            if let Some(length) = keyword_match_len(&title[index..]) {
                let replace = best
                    .as_ref()
                    .is_none_or(|(best_index, _)| index < *best_index);
                if replace {
                    if let Some(keyword) = title.get(index..index + length) {
                        best = Some((index, keyword.to_owned()));
                    }
                }
            }
        }
    }
    best.map(|(_, keyword)| keyword)
}

fn choose_cache_victim(
    entries: &[Value],
    round_index: i64,
) -> BenchResult<(String, String, String)> {
    let mut candidates: Vec<(String, String, String)> = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let title = object
            .get("title")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let domain = object
            .get("domain")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let torrent_hash = object
            .get("hash")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let (Some(title), Some(domain), Some(torrent_hash)) = (title, domain, torrent_hash) else {
            continue;
        };
        let Some(keyword) = extract_cache_keyword(title) else {
            continue;
        };
        candidates.push((keyword, domain.to_owned(), torrent_hash.to_owned()));
    }
    if candidates.is_empty() {
        let samples: Vec<String> = entries
            .iter()
            .take(3)
            .filter_map(|entry| entry.get("title").and_then(Value::as_str))
            .map(|title| title.chars().take(120).collect::<String>())
            .collect();
        return fail(format!(
            "no torrent cache entry has an extractable Show/Stream keyword; sample titles: {samples:?}"
        ));
    }
    let prefixes = [
        format!("Show-r{round_index}-"),
        format!("Stream-r{round_index}-"),
    ];
    for (keyword, domain, torrent_hash) in &candidates {
        if prefixes.iter().any(|prefix| keyword.starts_with(prefix)) {
            return Ok((keyword.clone(), domain.clone(), torrent_hash.clone()));
        }
    }
    let Some((keyword, domain, torrent_hash)) = candidates.into_iter().next() else {
        return fail("no torrent cache victim candidate");
    };
    Ok((keyword, domain, torrent_hash))
}

fn has_cache_entry(entries: &[Value], key: &(String, String)) -> bool {
    entries.iter().any(|entry| {
        entry.get("domain").and_then(Value::as_str) == Some(key.0.as_str())
            && entry.get("hash").and_then(Value::as_str) == Some(key.1.as_str())
    })
}

fn assert_cache_count(count: u64, label: &str) -> BenchResult<()> {
    if count == 0 {
        return fail(format!("torrent cache is empty ({label})"));
    }
    if count > CACHE_HARD_CAP {
        return fail(format!(
            "torrent cache exceeded hard cap {CACHE_HARD_CAP}: {count} ({label})"
        ));
    }
    Ok(())
}

struct Bench {
    http: reqwest::Client,
    base: String,
    token: String,
    cookie: String,
    mock_port: u16,
    site_ids: Vec<i64>,
    site_id_by_domain: HashMap<String, i64>,
    site_name_by_domain: HashMap<String, String>,
    expected_site_names: BTreeSet<String>,
    html_site_id: i64,
    html_site_name: String,
    qb_downloader_id: i64,
    tr_downloader_id: i64,
}

impl Bench {
    async fn bootstrap(base: String, site_port: u16, downloader_port: u16) -> BenchResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        let mut bench = Self {
            http,
            base,
            token: String::new(),
            cookie: String::new(),
            mock_port: site_port,
            site_ids: Vec::new(),
            site_id_by_domain: HashMap::new(),
            site_name_by_domain: HashMap::new(),
            expected_site_names: BTreeSet::new(),
            html_site_id: 0,
            html_site_name: "HTML Site".to_owned(),
            qb_downloader_id: 0,
            tr_downloader_id: 0,
        };
        let admin_password = "route-a-admin-password";
        let init_body = json!({
            "username": "admin",
            "password": admin_password,
            "confirm_password": admin_password,
            "api_key": "route-a-benchmark-api-key",
        });
        let response = bench
            .send(
                Method::POST,
                "/api/v1/auth/initialization",
                Auth::None,
                Some(&init_body),
                Duration::from_secs(30),
            )
            .await?;
        if response.status != 201 {
            return fail(format!(
                "initialization failed: {} {}",
                response.status,
                preview(&response.body)
            ));
        }
        let login_body = json!({
            "username": "admin",
            "password": admin_password,
        });
        let response = bench
            .send(
                Method::POST,
                "/api/v1/auth/login",
                Auth::None,
                Some(&login_body),
                Duration::from_secs(30),
            )
            .await?;
        if response.status != 200 {
            return fail(format!(
                "login failed: {} {}",
                response.status,
                preview(&response.body)
            ));
        }
        let login_value = response.json()?;
        let token = login_value
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("login response missing access_token")?
            .to_owned();
        let set_cookie = response
            .headers
            .get(SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let cookie = set_cookie.split(';').next().unwrap_or("").trim().to_owned();
        if !cookie.starts_with("omnipilot_resource=") {
            return fail(format!(
                "login response did not issue resource cookie: {cookie:?}"
            ));
        }
        bench.token = token;
        bench.cookie = cookie;
        let specs = [
            (
                "HTML Site",
                "html.site",
                format!("http://127.0.0.1:{site_port}/html/"),
                json!({
                    "schema": "nexusphp",
                    "search_path": "/html/torrents.php?search={keyword}&page={page}",
                }),
                None,
            ),
            (
                "RSS Site",
                "rss.site",
                format!("http://127.0.0.1:{site_port}/rss/"),
                json!({ "schema": "torznab" }),
                Some(format!("http://127.0.0.1:{site_port}/rss/rss.xml")),
            ),
            (
                "JSON Site",
                "json.site",
                format!("http://127.0.0.1:{site_port}/json/"),
                json!({
                    "schema": "unit3d",
                    "search_path": "/json/api/torrents?search={keyword}&page={page}&perPage=100",
                }),
                None,
            ),
        ];
        for (index, (name, domain, url, note, rss)) in specs.iter().enumerate() {
            let mut payload = json!({
                "name": name,
                "domain": domain,
                "url": url,
                "priority": index + 1,
                "is_active": true,
                "timeout": 10,
                "note": note,
                "cookie": "session=mock-cookie",
            });
            if let Some(rss) = rss {
                payload["rss"] = json!(rss);
            }
            let created = bench
                .api_json("POST", "/api/v1/sites", Some(&payload), &[201])
                .await?;
            let site_id = created
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| format!("site {name} creation returned no id"))?;
            bench.site_ids.push(site_id);
            bench
                .site_id_by_domain
                .insert((*domain).to_owned(), site_id);
            bench
                .site_name_by_domain
                .insert((*domain).to_owned(), (*name).to_owned());
            bench.expected_site_names.insert((*name).to_owned());
        }
        let qb = bench
            .api_json(
                "POST",
                "/api/v1/downloaders",
                Some(&json!({
                    "name": "Bench qBittorrent",
                    "kind": "qbittorrent",
                    "base_url": format!("http://127.0.0.1:{downloader_port}"),
                    "username": "admin",
                    "password": "bench-pass",
                    "is_default": true,
                    "timeout_secs": 5,
                })),
                &[201],
            )
            .await?;
        bench.qb_downloader_id = qb
            .get("id")
            .and_then(Value::as_i64)
            .ok_or("qBittorrent downloader creation returned no id")?;
        let tr = bench
            .api_json(
                "POST",
                "/api/v1/downloaders",
                Some(&json!({
                    "name": "Bench Transmission",
                    "kind": "transmission",
                    "base_url": format!("http://127.0.0.1:{downloader_port}"),
                    "username": "admin",
                    "password": "bench-pass",
                    "is_default": false,
                    "timeout_secs": 5,
                })),
                &[201],
            )
            .await?;
        bench.tr_downloader_id = tr
            .get("id")
            .and_then(Value::as_i64)
            .ok_or("Transmission downloader creation returned no id")?;
        let listed = bench
            .api_json("GET", "/api/v1/sites?page=1&page_size=50", None, &[200])
            .await?;
        let listed_items = page_items(&listed)?;
        if listed_items.len() != 3 {
            return fail(format!("expected 3 sites, got {}", listed_items.len()));
        }
        bench.html_site_id = *bench
            .site_id_by_domain
            .get("html.site")
            .ok_or("html site missing")?;
        Ok(bench)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        auth: Auth<'_>,
        body: Option<&Value>,
        timeout: Duration,
    ) -> BenchResult<HttpResponse> {
        let mut builder = self
            .http
            .request(method, format!("{}{}", self.base, path))
            .timeout(timeout)
            .header(CONNECTION, "close");
        builder = match auth {
            Auth::None => builder,
            Auth::Bearer(token) => builder.bearer_auth(token),
            Auth::Cookie(cookie) => builder.header(COOKIE, cookie),
        };
        if let Some(payload) = body {
            builder = builder
                .header(CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(payload)?);
        }
        let response = builder.send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await?.to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    async fn api(
        &self,
        method: &str,
        path: &str,
        payload: Option<&Value>,
        expected: &[u16],
    ) -> BenchResult<Option<Value>> {
        let method = Method::from_bytes(method.as_bytes())
            .map_err(|error| format!("invalid HTTP method: {error}"))?;
        let method_label = method.as_str().to_owned();
        let response = self
            .send(
                method,
                path,
                Auth::Bearer(&self.token),
                payload,
                Duration::from_secs(30),
            )
            .await?;
        if !expected.contains(&response.status) {
            return fail(format!(
                "API failed ({}) {method_label} {path}: {}",
                response.status,
                preview(&response.body)
            ));
        }
        if response.status == 204 || response.body.is_empty() {
            return Ok(None);
        }
        Ok(Some(response.json()?))
    }

    async fn api_json(
        &self,
        method: &str,
        path: &str,
        payload: Option<&Value>,
        expected: &[u16],
    ) -> BenchResult<Value> {
        match self.api(method, path, payload, expected).await? {
            Some(value) => Ok(value),
            None => fail(format!("API {method} {path} returned an empty body")),
        }
    }

    fn search_title_path(&self, keyword: &str) -> String {
        self.search_title_path_for(keyword, &self.site_ids)
    }

    fn search_title_path_for(&self, keyword: &str, ids: &[i64]) -> String {
        let sites = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        format!(
            "/api/v1/search/title?keyword={}&media_type=tv&page=1&page_size=200&sites={sites}",
            encode_component(keyword)
        )
    }

    fn stream_title_path(&self, keyword: &str) -> String {
        let sites = self
            .site_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "/api/v1/search/title/stream?keyword={}&media_type=tv&sites={sites}",
            encode_component(keyword)
        )
    }

    fn assert_search_payload(
        &self,
        payload: &Value,
        keyword: &str,
        expected: Option<&BTreeSet<String>>,
    ) -> BenchResult<BTreeSet<String>> {
        let items = page_items(payload)?;
        if items.is_empty() {
            return fail(format!("search returned no items for {keyword:?}"));
        }
        let page = payload.get("page").and_then(Value::as_u64);
        let page_size = payload.get("page_size").and_then(Value::as_u64);
        if page != Some(1) || page_size != Some(200) {
            return fail(format!(
                "unexpected page metadata: {:?}/{:?}",
                payload.get("page"),
                payload.get("page_size")
            ));
        }
        let names = result_site_names(items);
        let required = expected.unwrap_or(&self.expected_site_names);
        let missing: Vec<&String> = required.difference(&names).collect();
        if !missing.is_empty() {
            return fail(format!(
                "search {keyword:?} missed sites {missing:?}; got {:?}",
                names.iter().collect::<Vec<_>>()
            ));
        }
        Ok(names)
    }

    async fn run_search(&self, keyword: &str) -> BenchResult<BTreeSet<String>> {
        let path = self.search_title_path(keyword);
        let response = self
            .send(
                Method::GET,
                &path,
                Auth::Bearer(&self.token),
                None,
                Duration::from_secs(30),
            )
            .await?;
        if response.status != 200 {
            return fail(format!(
                "search failed ({}) keyword={keyword:?}: {}",
                response.status,
                preview(&response.body)
            ));
        }
        let payload = response.json()?;
        self.assert_search_payload(&payload, keyword, None)
    }

    async fn run_sse(&self, keyword: &str) -> BenchResult<String> {
        let path = self.stream_title_path(keyword);
        let response = self
            .send(
                Method::GET,
                &path,
                Auth::Cookie(&self.cookie),
                None,
                Duration::from_secs(30),
            )
            .await?;
        if response.status != 200 {
            return fail(format!(
                "SSE failed ({}) keyword={keyword:?}: {}",
                response.status,
                preview(&response.body)
            ));
        }
        let content_type = response
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !content_type.contains("text/event-stream") {
            return fail(format!("unexpected SSE content type: {content_type:?}"));
        }
        let events = parse_sse(&response.body)?;
        validate_sse_events(&events, &self.expected_site_names)
    }

    async fn list_torrent_cache(&self) -> BenchResult<(u64, Vec<Value>)> {
        let body = self
            .api_json(
                "GET",
                "/api/v1/torrents/cache?page=1&page_size=200&brief=true",
                None,
                &[200],
            )
            .await?;
        let items = page_items(&body)?;
        let count = body
            .get("total")
            .and_then(Value::as_u64)
            .ok_or("torrent cache response missing total")?;
        Ok((count, items.to_vec()))
    }

    async fn cache_round(&self, round_index: i64) -> BenchResult<u64> {
        let (count, entries) = self.list_torrent_cache().await?;
        assert_cache_count(count, &format!("round {round_index} initial"))?;
        if entries.is_empty() {
            return fail(format!(
                "torrent cache reports {count} entries but returned no data"
            ));
        }
        let (keyword, domain, torrent_hash) = choose_cache_victim(&entries, round_index)?;
        let key = (domain.clone(), torrent_hash.clone());
        let delete_path = format!(
            "/api/v1/torrents/cache/{}/{}",
            encode_component(&domain),
            encode_component(&torrent_hash)
        );
        self.api("DELETE", &delete_path, None, &[204]).await?;
        let (_, after_delete) = self.list_torrent_cache().await?;
        if has_cache_entry(&after_delete, &key) {
            return fail(format!(
                "torrent cache entry still present after delete: {key:?}"
            ));
        }
        let refill_site_id = self.site_id_by_domain.get(&domain).copied();
        let refill_site_name = self.site_name_by_domain.get(&domain).cloned();
        let refill_expected: BTreeSet<String> = match refill_site_name {
            Some(name) => BTreeSet::from([name]),
            None => self.expected_site_names.clone(),
        };
        for attempt in 1..=CACHE_REFILL_ATTEMPTS {
            let path = match refill_site_id {
                Some(site_id) => self.search_title_path_for(&keyword, &[site_id]),
                None => self.search_title_path(&keyword),
            };
            let response = self
                .send(
                    Method::GET,
                    &path,
                    Auth::Bearer(&self.token),
                    None,
                    Duration::from_secs(30),
                )
                .await?;
            if response.status != 200 {
                return fail(format!(
                    "cache refill search failed ({}) keyword={keyword:?}: {}",
                    response.status,
                    preview(&response.body)
                ));
            }
            let payload = response.json()?;
            self.assert_search_payload(&payload, &keyword, Some(&refill_expected))?;
            let (refill_count, refilled) = self.list_torrent_cache().await?;
            assert_cache_count(
                refill_count,
                &format!("round {round_index} refill attempt {attempt}"),
            )?;
            if has_cache_entry(&refilled, &key) {
                return Ok(refill_count);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        fail(format!(
            "torrent cache entry {key:?} was not refilled by keyword {keyword:?} after {CACHE_REFILL_ATTEMPTS} searches"
        ))
    }

    async fn downloader_round(&self, round_index: i64) -> BenchResult<()> {
        let mut created: Vec<(i64, String)> = Vec::new();
        for index in 0..4i64 {
            let hash_hex = format!(
                "{:04x}{:04x}{}",
                round_index & 0xFFFF,
                index,
                "ab".repeat(16)
            );
            let magnet = format!(
                "magnet:?xt=urn:btih:{hash_hex}&dn=Bench%20Torrent%20{round_index}-{index}"
            );
            let downloader_id = if index % 2 == 0 {
                self.qb_downloader_id
            } else {
                self.tr_downloader_id
            };
            let payload = self
                .api_json(
                    "POST",
                    "/api/v1/downloads",
                    Some(&json!({
                        "enclosure": magnet,
                        "downloader_id": downloader_id,
                        "media_type": "movie",
                        "title": format!("Bench Torrent {round_index}-{index}"),
                        "tags": ["bench"],
                    })),
                    &[201],
                )
                .await?;
            if payload.get("info_hash").and_then(Value::as_str) != Some(hash_hex.as_str()) {
                return fail(format!(
                    "download hash mismatch: {:?} != {hash_hex}",
                    payload.get("info_hash")
                ));
            }
            created.push((downloader_id, hash_hex));
        }
        let live = self
            .api_json("GET", "/api/v1/downloads?page=1&page_size=50", None, &[200])
            .await?;
        let live_total = live.get("total").and_then(Value::as_u64).unwrap_or(0);
        if live_total < 4 {
            return fail(format!("live downloads total too small: {live_total}"));
        }
        if live
            .get("warnings")
            .and_then(Value::as_array)
            .is_some_and(|warnings| !warnings.is_empty())
        {
            return fail(format!(
                "unexpected downloader warnings: {:?}",
                live.get("warnings")
            ));
        }
        let items = live
            .get("items")
            .and_then(Value::as_array)
            .ok_or("downloads response missing items")?;
        let listed_hashes: BTreeSet<&str> = items
            .iter()
            .filter_map(|item| item.get("info_hash").and_then(Value::as_str))
            .collect();
        for (_, hash_hex) in &created {
            if !listed_hashes.contains(hash_hex.as_str()) {
                return fail(format!("live downloads missing {hash_hex}"));
            }
        }
        let Some((_, qb_hash)) = created.first() else {
            return fail("download round created no torrents");
        };
        self.api(
            "POST",
            &format!(
                "/api/v1/downloads/{}/{qb_hash}/pause",
                self.qb_downloader_id
            ),
            None,
            &[204],
        )
        .await?;
        let paused = self
            .api_json(
                "GET",
                &format!(
                    "/api/v1/downloads?downloader_id={}&status=paused",
                    self.qb_downloader_id
                ),
                None,
                &[200],
            )
            .await?;
        if paused.get("total").and_then(Value::as_u64).unwrap_or(0) < 1 {
            return fail("paused filter returned no paused torrent");
        }
        self.api(
            "POST",
            &format!(
                "/api/v1/downloads/{}/{qb_hash}/resume",
                self.qb_downloader_id
            ),
            None,
            &[204],
        )
        .await?;
        self.api(
            "PATCH",
            &format!("/api/v1/downloads/{}/{qb_hash}", self.qb_downloader_id),
            Some(&json!({
                "download_limit": 1024,
                "upload_limit": 0,
                "tags": ["bench", "hd"],
                "category": "bench",
                "save_path": "/downloads/bench",
            })),
            &[200],
        )
        .await?;
        for (downloader_id, hash_hex) in &created {
            self.api(
                "DELETE",
                &format!("/api/v1/downloads/{downloader_id}/{hash_hex}?delete_files=false"),
                None,
                &[204],
            )
            .await?;
        }
        let remaining = self
            .api_json("GET", "/api/v1/downloads?page=1&page_size=50", None, &[200])
            .await?;
        if remaining.get("total").and_then(Value::as_u64) != Some(0) {
            return fail(format!(
                "deleted downloads still live: {:?}",
                remaining.get("total")
            ));
        }
        println!("  downloader round {round_index}: pushed=4 live=4 paused=1 updated=1 deleted=4");
        Ok(())
    }

    async fn round_work(&self, round_index: i64) -> BenchResult<u64> {
        let keywords: Vec<String> = (0..SEARCHES_PER_ROUND)
            .map(|index| format!("Show-r{round_index}-{index}"))
            .collect();
        let results = join_all(keywords.iter().map(|keyword| self.run_search(keyword))).await;
        for result in results {
            result?;
        }
        let stream_keywords: Vec<String> = (0..SSE_PER_ROUND)
            .map(|index| format!("Stream-r{round_index}-{index}"))
            .collect();
        let summaries = join_all(stream_keywords.iter().map(|keyword| self.run_sse(keyword))).await;
        let mut collected = Vec::with_capacity(SSE_PER_ROUND);
        for summary in summaries {
            collected.push(summary?);
        }
        for (index, summary) in collected.iter().enumerate() {
            println!("  SSE[{round_index}:{index}] {summary}");
        }
        let cache_count = self.cache_round(round_index).await?;
        let temp_payload = json!({
            "name": format!("Temp Site {round_index}"),
            "domain": format!("temp-{round_index}.site"),
            "url": format!("http://127.0.0.1:{}/html/", self.mock_port),
            "priority": 100 + round_index,
            "is_active": true,
            "timeout": 10,
            "note": { "schema": "nexusphp" },
        });
        let created = self
            .api_json("POST", "/api/v1/sites", Some(&temp_payload), &[201])
            .await?;
        let temp_id = created
            .get("id")
            .and_then(Value::as_i64)
            .ok_or("temporary site creation returned no id")?;
        let fetched = self
            .api_json("GET", &format!("/api/v1/sites/{temp_id}"), None, &[200])
            .await?;
        if fetched.get("id").and_then(Value::as_i64) != Some(temp_id) {
            return fail("temporary site id mismatch");
        }
        self.api(
            "PUT",
            "/api/v1/sites/priorities",
            Some(&json!([{ "id": temp_id, "priority": 200 }])),
            &[204],
        )
        .await?;
        self.api("DELETE", &format!("/api/v1/sites/{temp_id}"), None, &[204])
            .await?;
        self.downloader_round(round_index).await?;
        Ok(cache_count)
    }

    async fn malicious_round(&self, round_index: i64) -> BenchResult<u64> {
        let keyword = format!("Malicious-r{round_index}-0");
        let path = format!(
            "/api/v1/sites/{}/resources?keyword={}&media_type=tv&page=1&page_size=200",
            self.html_site_id,
            encode_component(&keyword)
        );
        let response = self
            .send(
                Method::GET,
                &path,
                Auth::Bearer(&self.token),
                None,
                Duration::from_secs(30),
            )
            .await?;
        if response.status != 200 {
            return fail(format!(
                "malicious browse failed ({}) keyword={keyword:?}: {}",
                response.status,
                preview(&response.body)
            ));
        }
        let payload = response.json()?;
        let items = page_items(&payload)?;
        let total = payload.get("total").and_then(Value::as_u64);
        if total != Some(MALICIOUS_ROW_COUNT as u64) {
            return fail(format!(
                "malicious browse expected total {MALICIOUS_ROW_COUNT}, got {:?}",
                payload.get("total")
            ));
        }
        let page_size = payload.get("page_size").and_then(Value::as_u64);
        if items.len() != 200 || page_size != Some(200) {
            return fail(format!(
                "malicious browse expected 200 sliced items, got {}",
                items.len()
            ));
        }
        let names: BTreeSet<&str> = items
            .iter()
            .filter_map(|item| item.get("site_name").and_then(Value::as_str))
            .collect();
        if !names.contains(self.html_site_name.as_str()) {
            return fail(format!(
                "malicious browse did not hit {:?}; got {:?}",
                self.html_site_name,
                names.iter().collect::<Vec<_>>()
            ));
        }
        let (cache_count, _) = self.list_torrent_cache().await?;
        assert_cache_count(cache_count, "malicious round")?;
        println!(
            "malicious round: total={MALICIOUS_ROW_COUNT} nested-HTML rows parsed via '{}' resources; cache entries {cache_count}",
            self.html_site_name
        );
        self.downloader_round(round_index).await?;
        Ok(cache_count)
    }
}

async fn wait_healthy(base: &str) -> BenchResult<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()?;
    for _ in 0..120 {
        match client
            .get(format!("{base}/health/live"))
            .header(CONNECTION, "close")
            .send()
            .await
        {
            Ok(response) if response.status().as_u16() == 200 => return Ok(()),
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    fail("server did not become healthy")
}

async fn run(args: Args) -> BenchResult<ExitCode> {
    let server_bin = resolve_server_bin(args.server_bin.as_deref())?;
    let data_dir = create_temp_data_dir()?;
    let site_mock = spawn_site_mock().await?;
    let downloader_mock = spawn_downloader_mock().await?;
    let _mocks = MockTaskGuard(vec![site_mock.handle, downloader_mock.handle]);
    let port = free_port()?;
    let child = ChildGuard::spawn(&server_bin, port, &data_dir.path)?;
    let pid = child.id();
    let base = format!("http://127.0.0.1:{port}");
    wait_healthy(&base).await?;
    let mut sampler = RssSampler::start(pid, Duration::from_millis(RSS_SAMPLE_INTERVAL_MS));
    let bench = Bench::bootstrap(base, site_mock.port, downloader_mock.port).await?;
    for warmup_index in 0..args.warmup_rounds {
        bench.round_work(-1 - i64::try_from(warmup_index)?).await?;
    }
    let mut steady_samples: Vec<u64> = Vec::new();
    for round_index in 0..args.rounds {
        let index = i64::try_from(round_index)?;
        let cache_count = bench.round_work(index).await?;
        let rss_kb = read_rss_kb(pid).ok_or("failed to read server RSS after steady round")?;
        steady_samples.push(rss_kb);
        println!(
            "round {}: end RSS {rss_kb} KB ({:.2} MB), cache entries {cache_count}",
            round_index + 1,
            rss_kb as f64 / 1024.0
        );
    }
    let malicious_round_index = i64::try_from(args.rounds)?;
    let malicious_cache_count = bench.malicious_round(malicious_round_index).await?;
    let malicious_end_rss =
        read_rss_kb(pid).ok_or("failed to read server RSS after malicious round")?;
    let (runtime_peak, sample_count) = sampler.snapshot();
    println!(
        "malicious round: end RSS {malicious_end_rss} KB ({:.2} MB), runtime peak {runtime_peak} KB ({:.2} MB), samples {sample_count}, cache entries {malicious_cache_count}",
        malicious_end_rss as f64 / 1024.0,
        runtime_peak as f64 / 1024.0
    );
    sampler.stop();
    let (runtime_peak, sample_count) = sampler.snapshot();
    if sample_count == 0 {
        return fail("RSS sampler collected no samples");
    }
    if steady_samples.is_empty() {
        return fail("no steady-state round samples collected");
    }
    let steady_peak = steady_samples.iter().copied().max().unwrap_or(0);
    let growth = match (steady_samples.first(), steady_samples.last()) {
        (Some(first), Some(last)) => i64::try_from(*last)? - i64::try_from(*first)?,
        _ => 0,
    };
    println!(
        "steady end-of-round RSS: {}",
        steady_samples
            .iter()
            .map(|value| format!("{value} KB"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "RSS samples: {sample_count} (interval {RSS_SAMPLE_INTERVAL_MS} ms); steady peak {steady_peak} KB ({:.2} MB); runtime peak {runtime_peak} KB ({:.2} MB); growth round1->last {growth} KB",
        steady_peak as f64 / 1024.0,
        runtime_peak as f64 / 1024.0
    );
    let steady_budget_kb = mb_to_kb(args.steady_budget_mb);
    let peak_budget_kb = mb_to_kb(args.peak_budget_mb);
    let growth_budget_kb = mb_to_kb(args.growth_budget_mb);
    let mut failed = false;
    if steady_peak > steady_budget_kb {
        eprintln!("FAIL: steady peak RSS {steady_peak} KB exceeds {steady_budget_kb} KB");
        failed = true;
    }
    if runtime_peak > peak_budget_kb {
        eprintln!("FAIL: runtime peak RSS {runtime_peak} KB exceeds {peak_budget_kb} KB");
        failed = true;
    }
    if malicious_end_rss > peak_budget_kb {
        eprintln!(
            "FAIL: malicious-round end RSS {malicious_end_rss} KB exceeds {peak_budget_kb} KB"
        );
        failed = true;
    }
    if growth > i64::try_from(growth_budget_kb)? {
        eprintln!("FAIL: RSS growth {growth} KB exceeds {growth_budget_kb} KB");
        failed = true;
    }
    if failed {
        return Ok(ExitCode::from(1));
    }
    println!("PASS: steady and peak RSS within budget");
    Ok(ExitCode::SUCCESS)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = match parse_args(env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("error: {message}");
            return ExitCode::from(2);
        }
    };
    if args.help {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match run(args).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}
