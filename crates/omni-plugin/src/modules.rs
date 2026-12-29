//! 五个纯 Rust 内置模块的实际执行逻辑（无脚本运行时）。

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use omni_clients::{MediaServerClient, SiteHttpRequest, SiteRateLimits};
use omni_core::Event;
use omni_storage::{BuiltinModuleRecord, MediaServerRecord, SiteRecord};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::config::truncate_utf8;
use crate::context::PluginContext;
use crate::notifications::NotificationDispatcher;

/// 字幕扩展名白名单。
pub const SUBTITLE_EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];
const MAX_SUBTITLE_ITEMS: usize = 32;
const MAX_SITE_CHECKIN_SITES: usize = 64;
const MAX_MEDIA_SERVERS: usize = 32;
const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONFIG_SUMMARY_CHARS: usize = 512;

/// 一次模块运行的结果（摘要绝不含凭据）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModuleRunOutcome {
    /// 模块 ID。
    pub id: String,
    /// `ok` 或 `error`。
    pub status: String,
    /// 安全摘要（≤512 字节）。
    pub summary: String,
}

impl ModuleRunOutcome {
    fn ok(id: &str, summary: impl Into<String>) -> Self {
        Self {
            id: id.to_owned(),
            status: "ok".to_owned(),
            summary: truncate_utf8(summary.into().trim(), MAX_CONFIG_SUMMARY_CHARS),
        }
    }

    fn error(id: &str, summary: impl Into<String>) -> Self {
        Self {
            id: id.to_owned(),
            status: "error".to_owned(),
            summary: truncate_utf8(
                &format!("error: {}", summary.into().trim()),
                MAX_CONFIG_SUMMARY_CHARS,
            ),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SiteCheckinConfig {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    site_ids: Option<Vec<i64>>,
}

fn parse_config<T: for<'de> Deserialize<'de> + Default>(
    config: &serde_json::Value,
) -> Result<T, String> {
    if config.is_null() {
        return Ok(T::default());
    }
    if !config.is_object() {
        return Err("module config must be a JSON object".to_owned());
    }
    serde_json::from_value(config.clone()).map_err(|error| {
        // 绝不回显 serde 的原始值/JSON 片段（可能含凭据）。
        if error.to_string().starts_with("unknown field") {
            "invalid module config: unknown field".to_owned()
        } else {
            "invalid module config: schema mismatch".to_owned()
        }
    })
}

fn validate_site_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || !trimmed.starts_with('/')
        || trimmed.contains("..")
        || trimmed.contains("://")
        || trimmed.chars().any(char::is_control)
    {
        return Err("site checkin path must be a safe absolute path".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn site_request<'a>(site: &'a SiteRecord, url: &'a Url, timeout_secs: u64) -> SiteHttpRequest<'a> {
    SiteHttpRequest {
        site_id: site.id,
        url,
        cookie: site.cookie.as_deref(),
        user_agent: site.ua.as_deref(),
        apikey: site.apikey.as_deref(),
        token: site.token.as_deref(),
        extra_headers: &[],
        limits: SiteRateLimits::from_site(site),
        timeout: Duration::from_secs(timeout_secs.clamp(1, 60)),
        secrets: &[],
    }
}

async fn run_site_checkin(ctx: &PluginContext, config: &serde_json::Value) -> ModuleRunOutcome {
    let config: SiteCheckinConfig = match parse_config(config) {
        Ok(config) => config,
        Err(error) => return ModuleRunOutcome::error("site_checkin", error),
    };
    let path = match validate_site_path(config.path.as_deref().unwrap_or("/attendance.php")) {
        Ok(path) => path,
        Err(error) => return ModuleRunOutcome::error("site_checkin", error),
    };
    let method = config
        .method
        .as_deref()
        .unwrap_or("POST")
        .trim()
        .to_ascii_uppercase();
    if !matches!(method.as_str(), "GET" | "POST") {
        return ModuleRunOutcome::error("site_checkin", "method must be GET or POST");
    }
    let body = config.body.as_deref().unwrap_or("");
    let content_type = config
        .content_type
        .as_deref()
        .unwrap_or("application/x-www-form-urlencoded");
    if body.len() > 16 * 1024 {
        return ModuleRunOutcome::error("site_checkin", "body exceeds 16 KiB");
    }
    if let Some(ids) = &config.site_ids {
        if ids.len() > MAX_SITE_CHECKIN_SITES {
            return ModuleRunOutcome::error(
                "site_checkin",
                format!("site_ids cannot exceed {MAX_SITE_CHECKIN_SITES}"),
            );
        }
    }
    let sites = match ctx.sites.list_active().await {
        Ok(sites) => sites,
        Err(_) => return ModuleRunOutcome::error("site_checkin", "failed to load sites"),
    };
    let selected: HashSet<i64> = config.site_ids.unwrap_or_default().into_iter().collect();
    let mut total = 0_usize;
    let mut ok = 0_usize;
    let mut failed = 0_usize;
    for site in sites {
        if total >= MAX_SITE_CHECKIN_SITES {
            break;
        }
        if !selected.is_empty() && !selected.contains(&site.id) {
            continue;
        }
        total += 1;
        let url = match Url::parse(&format!("{}{}", site.url.trim_end_matches('/'), path)) {
            Ok(url) => url,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        let timeout_secs = u64::try_from(site.timeout).unwrap_or(15);
        let result = if method == "GET" {
            ctx.http
                .site_get(site_request(&site, &url, timeout_secs))
                .await
                .map(|_| ())
        } else {
            ctx.http
                .site_post(
                    site_request(&site, &url, timeout_secs),
                    body.as_bytes(),
                    content_type,
                )
                .await
                .map(|_| ())
        };
        match result {
            Ok(()) => ok += 1,
            Err(_) => failed += 1,
        }
    }
    let summary = json!({"total": total, "ok": ok, "failed": failed}).to_string();
    if failed == 0 {
        ModuleRunOutcome::ok("site_checkin", summary)
    } else {
        ModuleRunOutcome::error("site_checkin", summary)
    }
}

async fn run_site_stats_sync(ctx: &PluginContext) -> ModuleRunOutcome {
    let sites = match ctx.sites.list_all().await {
        Ok(sites) => sites,
        Err(_) => return ModuleRunOutcome::error("site_stats_sync", "failed to load sites"),
    };
    let stats = match ctx.site_stats.list_all().await {
        Ok(stats) => stats,
        Err(_) => return ModuleRunOutcome::error("site_stats_sync", "failed to load site stats"),
    };
    let active_sites = sites.iter().filter(|site| site.is_active).count();
    let total_success: i64 = stats.iter().map(|stat| stat.success).sum();
    let total_fail: i64 = stats.iter().map(|stat| stat.fail).sum();
    let failing_domains = stats.iter().filter(|stat| stat.last_state != 0).count();
    let summary = json!({
        "sites": sites.len(),
        "active_sites": active_sites,
        "stat_rows": stats.len(),
        "total_success": total_success,
        "total_fail": total_fail,
        "failing_domains": failing_domains
    })
    .to_string();
    ModuleRunOutcome::ok("site_stats_sync", summary)
}

async fn refresh_media_servers(ctx: &PluginContext, server_ids: &[i64]) -> (usize, usize, usize) {
    let servers = match ctx.media_servers.list_active().await {
        Ok(servers) => servers,
        Err(_) => return (0, 0, 1),
    };
    let selected: HashSet<i64> = server_ids.iter().copied().collect();
    let mut total = 0_usize;
    let mut ok = 0_usize;
    let mut failed = 0_usize;
    for server in servers {
        if total >= MAX_MEDIA_SERVERS {
            break;
        }
        if !selected.is_empty() && !selected.contains(&server.id) {
            continue;
        }
        total += 1;
        match refresh_one_media_server(ctx, &server).await {
            Ok(()) => ok += 1,
            Err(()) => failed += 1,
        }
    }
    (total, ok, failed)
}

async fn refresh_one_media_server(
    ctx: &PluginContext,
    record: &MediaServerRecord,
) -> Result<(), ()> {
    let client = MediaServerClient::from_record(ctx.http.clone(), record).map_err(|_| ())?;
    client.refresh_library().await.map_err(|_| ())
}

async fn run_media_refresh(ctx: &PluginContext, config: &serde_json::Value) -> ModuleRunOutcome {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct MediaRefreshConfig {
        #[serde(default)]
        debounce_ms: Option<u64>,
        #[serde(default)]
        server_ids: Option<Vec<i64>>,
    }
    let config: MediaRefreshConfig = match parse_config(config) {
        Ok(config) => config,
        Err(error) => return ModuleRunOutcome::error("media_refresh", error),
    };
    let _ = config.debounce_ms;
    let ids = config.server_ids.unwrap_or_default();
    if ids.len() > MAX_MEDIA_SERVERS {
        return ModuleRunOutcome::error(
            "media_refresh",
            format!("server_ids cannot exceed {MAX_MEDIA_SERVERS}"),
        );
    }
    let (total, ok, failed) = refresh_media_servers(ctx, &ids).await;
    let summary = json!({"total": total, "ok": ok, "failed": failed}).to_string();
    if failed == 0 {
        ModuleRunOutcome::ok("media_refresh", summary)
    } else {
        ModuleRunOutcome::error("media_refresh", summary)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubtitleItem {
    url: String,
    filename: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SubtitleFetchConfig {
    #[serde(default)]
    target_dir: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    items: Vec<SubtitleItem>,
}

fn is_windows_reserved_filename(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.']);
    let upper = base.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && (bytes.starts_with(b"COM") || bytes.starts_with(b"LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

/// 校验字幕文件名（单层文件名 + 严格扩展名白名单 + 无控制字符 + NAME_MAX/保留名）。
pub fn validate_subtitle_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 255
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.ends_with([' ', '.'])
        || trimmed.chars().any(|character| {
            character.is_control() || matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        })
        || is_windows_reserved_filename(trimmed)
    {
        return Err("subtitle filename must be a single safe file name".to_owned());
    }
    let path = Path::new(trimmed);
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "subtitle filename requires an extension".to_owned())?;
    if !SUBTITLE_EXTENSIONS.contains(&extension.as_str()) {
        return Err("subtitle extension must be srt/ass/ssa/vtt".to_owned());
    }
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if stem.is_empty() {
        return Err("subtitle filename stem must not be empty".to_owned());
    }
    Ok(format!("{stem}.{extension}"))
}

fn validate_subtitle_url(raw: &str) -> Result<Url, String> {
    if raw.chars().any(char::is_control) {
        return Err("subtitle url must not contain control characters".to_owned());
    }
    let url = omni_clients::validate_external_url_text(raw).map_err(|error| error.to_string())?;
    let extension = Path::new(url.path())
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "subtitle url requires an srt/ass/ssa/vtt extension".to_owned())?;
    if !SUBTITLE_EXTENSIONS.contains(&extension.as_str()) {
        return Err("subtitle url extension must be srt/ass/ssa/vtt".to_owned());
    }
    Ok(url)
}

async fn save_subtitle(
    ctx: &PluginContext,
    root: &Path,
    item: &SubtitleItem,
) -> Result<(), String> {
    let filename = validate_subtitle_filename(&item.filename)?;
    let url = validate_subtitle_url(&item.url)?;
    let mut secrets = Vec::new();
    for (_, value) in url.query_pairs() {
        if !value.is_empty() {
            secrets.push(value.into_owned());
        }
    }
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let bytes = ctx
        .http
        .external_get(
            "subtitle",
            &url,
            &[("Accept", "*/*")],
            Duration::from_secs(20),
            &secret_refs,
            ctx.allow_private_network(),
        )
        .await
        .map_err(|error| error.redact_secrets(&secret_refs).to_string())?;
    if bytes.len() > MAX_SUBTITLE_BYTES {
        return Err("subtitle response exceeds 4 MiB".to_owned());
    }
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || write_subtitle_atomic(&root, &filename, &bytes))
        .await
        .map_err(|error| format!("subtitle write task failed: {error}"))?
}

struct SubtitleTempGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for SubtitleTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn write_subtitle_atomic(root: &Path, filename: &str, bytes: &[u8]) -> Result<(), String> {
    let target = root.join(filename);
    if target.parent() != Some(root) {
        return Err("subtitle target escaped the target directory".to_owned());
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        if metadata.file_type().is_symlink() || metadata.is_dir() {
            return Err("subtitle target must not be a symlink or directory".to_owned());
        }
        // 已有普通文件也绝不覆盖。
        return Err("subtitle target already exists".to_owned());
    }
    let mut temp_guard: Option<SubtitleTempGuard> = None;
    let mut temp_path = PathBuf::new();
    let mut temp_file = None;
    for _ in 0..8 {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|error| format!("subtitle random source unavailable: {error}"))?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let candidate = root.join(format!(
            ".omnipilot-subtitle-{}-{suffix}.tmp",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                temp_path = candidate.clone();
                temp_file = Some(file);
                temp_guard = Some(SubtitleTempGuard {
                    path: candidate,
                    armed: true,
                });
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!("failed to create subtitle temp file: {error}"));
            }
        }
    }
    let mut file = temp_file.ok_or_else(|| "failed to allocate subtitle temp file".to_owned())?;
    file.write_all(bytes)
        .map_err(|error| format!("failed to write subtitle: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("failed to sync subtitle: {error}"))?;
    drop(file);
    // hard_link 原子创建目标且不会覆盖已存在的文件/符号链接（含并发竞态）。
    std::fs::hard_link(&temp_path, &target)
        .map_err(|error| format!("failed to finalize subtitle: {error}"))?;
    let _ = std::fs::remove_file(&temp_path);
    if let Some(guard) = temp_guard.as_mut() {
        guard.armed = false;
    }
    Ok(())
}

async fn run_subtitle_fetch(ctx: &PluginContext, config: &serde_json::Value) -> ModuleRunOutcome {
    let config: SubtitleFetchConfig = match parse_config(config) {
        Ok(config) => config,
        Err(error) => return ModuleRunOutcome::error("subtitle_fetch", error),
    };
    let Some(target_dir) = config
        .target_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return ModuleRunOutcome::error("subtitle_fetch", "target_dir is required");
    };
    if target_dir.chars().any(char::is_control)
        || Path::new(target_dir)
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        || !Path::new(target_dir).is_absolute()
    {
        return ModuleRunOutcome::error("subtitle_fetch", "target_dir is not safe");
    }
    let root = PathBuf::from(target_dir);
    let root = match tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&root)
            .map_err(|error| format!("cannot create target_dir: {error}"))?;
        let canonical =
            std::fs::canonicalize(&root).map_err(|_| "target_dir is not a directory".to_owned())?;
        if canonical.is_dir() {
            Ok(canonical)
        } else {
            Err("target_dir is not a directory".to_owned())
        }
    })
    .await
    {
        Ok(Ok(root)) => root,
        Ok(Err(message)) => return ModuleRunOutcome::error("subtitle_fetch", message),
        Err(_) => return ModuleRunOutcome::error("subtitle_fetch", "target_dir task failed"),
    };
    let mut items = config.items;
    if let (Some(url), Some(filename)) = (config.url, config.filename) {
        items.push(SubtitleItem { url, filename });
    }
    if items.len() > MAX_SUBTITLE_ITEMS {
        return ModuleRunOutcome::error(
            "subtitle_fetch",
            format!("subtitle items cannot exceed {MAX_SUBTITLE_ITEMS}"),
        );
    }
    let total = items.len();
    let mut saved = 0_usize;
    let mut failed = 0_usize;
    for item in &items {
        match save_subtitle(ctx, &root, item).await {
            Ok(()) => saved += 1,
            Err(_) => failed += 1,
        }
    }
    let summary = json!({"total": total, "saved": saved, "failed": failed}).to_string();
    if failed == 0 {
        ModuleRunOutcome::ok("subtitle_fetch", summary)
    } else {
        ModuleRunOutcome::error("subtitle_fetch", summary)
    }
}

/// 执行单个模块一次（不负责写回 `last_run_at`）。
pub async fn run_module_once(
    ctx: &PluginContext,
    record: &BuiltinModuleRecord,
) -> ModuleRunOutcome {
    match record.id.as_str() {
        "site_checkin" => run_site_checkin(ctx, &record.config).await,
        "site_stats_sync" => run_site_stats_sync(ctx).await,
        "notifications" => {
            let (ok, failed) = NotificationDispatcher::new(ctx.clone())
                .run_test_all()
                .await;
            let summary = json!({"ok": ok, "failed": failed}).to_string();
            if failed == 0 {
                ModuleRunOutcome::ok("notifications", summary)
            } else {
                ModuleRunOutcome::error("notifications", summary)
            }
        }
        "media_refresh" => run_media_refresh(ctx, &record.config).await,
        "subtitle_fetch" => run_subtitle_fetch(ctx, &record.config).await,
        other => ModuleRunOutcome::error(other, "unknown builtin module"),
    }
}

/// `media_refresh` 防抖监听：短时间多次 TransferCompleted 合并为一次刷新。
pub async fn run_media_refresh_listener(ctx: PluginContext, cancel: CancellationToken) {
    #[derive(Debug, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct ListenerConfig {
        #[serde(default)]
        debounce_ms: Option<u64>,
        #[serde(default)]
        server_ids: Option<Vec<i64>>,
    }
    let (debounce_ms, server_ids) = match ctx.modules.get_by_id("media_refresh").await {
        Ok(Some(record)) => match parse_config::<ListenerConfig>(&record.config) {
            Ok(config) => (
                config.debounce_ms.unwrap_or(1_000).clamp(100, 30_000),
                config.server_ids.unwrap_or_default(),
            ),
            Err(_) => (1_000, Vec::new()),
        },
        _ => (1_000, Vec::new()),
    };
    let window = Duration::from_millis(debounce_ms);
    let mut bus = ctx.events.subscribe();
    let mut deadline: Option<Instant> = None;
    loop {
        if let Some(until) = deadline {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                event = bus.recv() => {
                    match event {
                        Ok(event) if event.event_type == omni_core::OmniEvent::TransferCompleted => {
                            deadline = Some(Instant::now() + window);
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                            tracing::warn!(missed, "media_refresh listener lagged; scheduling compensating refresh");
                            deadline = Some(Instant::now() + window);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = tokio::time::sleep_until(until) => {
                    let _ = refresh_media_servers(&ctx, &server_ids).await;
                    deadline = None;
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                event = bus.recv() => {
                    match event {
                        Ok(event) if event.event_type == omni_core::OmniEvent::TransferCompleted => {
                            deadline = Some(Instant::now() + window);
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                            tracing::warn!(missed, "media_refresh listener lagged; scheduling compensating refresh");
                            deadline = Some(Instant::now() + window);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    }
}

/// 保留给未来模块扩展的事件辅助。
#[must_use]
pub fn event_is_transfer_completed(event: &Event) -> bool {
    event.event_type == omni_core::OmniEvent::TransferCompleted
}
